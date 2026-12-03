# Porting closure-rs

This document describes what closure-rs ports, what "byte-identical" means, how the port mirrors
the Java code, how fidelity is verified, and how the port follows upstream. The Rust conventions,
including where performance work may leave the Java structure, are in
[`crates/DESIGN.md`](../crates/DESIGN.md).

## 1. Goal and upstream reference

closure-rs is a Rust implementation of Closure Compiler whose observable behaviour is
**identical** to the Java reference at a pinned commit:

- the same output JS, byte for byte;
- the same diagnostics (type, level, file, line, column, message text);
- the same source maps;
- the same exit codes.

It is a faithful port, not a redesign: the Java code is ported as it is, the outputs must be
identical, and the port does not "improve" the optimizer or its output. A difference from the Java
compiler at the pinned commit is a porting defect.

**Reference:** `github.com/google/closure-compiler` release `v20261201`, commit
`89e9466d93386dd30793ecafb547fef221d09b0e` (2026-12-01), the release published on npm as
`google-closure-compiler@20261201.0.0` (registry tag `v20261201` in `scripts/references.tsv`).
`scripts/fetch_reference.sh` fetches it into `reference/closure-compiler-v20261201` (gitignored);
`oracle/REFERENCE.md` describes how the reference jar is built. The pin moves only when the port
is synced with upstream (§9), and only to an upstream release that is published on npm.

For orientation: the reference's `src` has about 278k lines of Java (`jscomp` 180k, `rhino` and
`rhino/jstype` together 30k) and its `test` about 398k lines. The externs and the runtime JS
libraries are data, reused verbatim (`crates/resources`).

## 2. Scope

**In scope:** everything reachable from `CommandLineRunner` with the flags that
[`scope/flags.txt`](../scope/flags.txt) lists as `in`. That file is generated from the pinned
`CommandLineRunner` by `scope/gen_flags.py`, which applies the exclusions below.

**Out of scope:**

- `refactoring/`
- `lint/` (the standalone linter)
- `instrumentation/`
- `ant/`
- `debugger`
- flags whose usage text says "DO NOT USE" or "experimental"
- J2CL-, Polymer- and Chrome-specific passes

A new exclusion is added to this list (and to `scope/gen_flags.py`), and only code reachable from
fewer than 0.5% of the D2 corpus runs (§4.4) may be excluded. The CLI refuses the flags and inputs
that would run excluded code (§2.1).

### 2.1 Out-of-scope features are refused

The `out` rows of `scope/flags.txt` configure code that is not ported: the instrumentation pass,
the Polymer, Chrome and J2CL passes, `ChromeCodingConvention` and the TypedAST output. Compiling
with them would crash or silently differ from Java, so closure-rs stops instead. The refusal is
reported like the Java compiler's own flag errors (a `FlagUsageException`): one line per refused
feature on stderr, `closure-rs does not support <flag>: <feature> is not part of the port.`,
nothing on stdout, no output files, exit code 255.

- `--instrument_for_coverage_option` other than NONE, `--chrome_pass` (also with
  `--third_party`) and `--typed_ast_output_file` with any value (Java serializes for the empty
  name too) are refused after the options are created, so the Java compiler's own flag errors
  (`--instrument_mapping_report` without PRODUCTION, PRODUCTION without
  `--instrument_mapping_report`, an unknown `--j2cl_pass` value) come first and stay identical.
- `--polymer_version` with any value is refused before the options are created (so before the
  Java compiler's own errors there): Java rejects a version other than 1 and 2 while creating
  them with an uncaught exception (`CompilerOptions#setPolymerVersion`), which the port would
  mirror as a panic.
- These flags are refused in every compilation level, including the ones where Java would not
  use them (WHITESPACE_ONLY, `--checks_only`).
- The J2CL passes. `--j2cl_pass` is AUTO by default (an empty value keeps AUTO). With AUTO the
  checks run `J2clSourceFileChecker`, which turns the J2CL passes on when an input's name ends in
  `.java.js` (`J2clSourceUtils.isJ2clSource`); every J2CL pass returns at once otherwise. The
  checks' J2CL passes (`J2clSourceFileChecker`, `J2clChecksPass`) are ported; the unported ones
  are all optimizations. So the refusal comes after the checks and before the optimizations, when
  the J2CL passes are on and the compilation optimizes: a J2CL input still compiles with
  `--j2cl_pass=OFF`, `--checks_only` and WHITESPACE_ONLY, and checks that halt the compilation
  are reported as in Java. The message names the first such input and suggests
  `--j2cl_pass=OFF`.

`--instrument_mapping_report`, `--production_instrumentation_array_name` and
`--remove_j2cl_asserts` are not refused on their own: only PRODUCTION instrumentation and the J2CL
passes read them, and those are refused.

## 3. Fidelity criteria

The port is complete when all of the following hold on the same commit:

| ID | Criterion |
|----|-----------|
| D1 | Every record of the unit corpus passes (§4.2). |
| D2 | Every pair of the real-world differential corpus matches Java in every option profile (§4.4). |
| D3 | Inputs outside the D2 corpus, which the port was never tuned on, match Java (§4.5). |
| D4 | 48 consecutive hours of differential fuzzing find no mismatch (§4.6). |
| D5 | Source maps match for every D2 case that requests one (§4.7). |
| D6 | Determinism: 10 repeated runs, and runs with 1, 4 and 16 threads, all produce identical bytes (§4.7). |
| D7 | Performance: on every benchmark in `bench/`, wall-clock time and peak RSS are at most Java's (`java -jar`, cold start, as users run it) (§4.7). |
| D8 | `cargo clippy -D warnings`, `cargo test` and every invariant of §6 pass; there is no `unsafe` code. |

## 4. Verification

### 4.1 Oracle

`oracle/` is a Java program that uses the reference compiler **as a library**; Closure's own
`src/` is never modified. It runs as a CLI and as a long-running server (to avoid JVM start-up
costs) and provides:

- `compile(options, inputs) → {output, diagnostics, sourcemap, exit_code}`;
- `compile_with_pass_dumps(...)`, the source after every pass (`--print_source_after_each_pass`),
  for bisecting a difference;
- `checks_to_typedast(options, inputs) → .typedast` (`SerializeTypedAstPass`) and
  `optimize_from_typedast(options, typedast) → output`;
- `parse_dump(input) → canonical AST JSON` (node type, children, properties, JSDoc, source
  positions).

Its `compile` output is byte-identical to the reference uberjar's across the D2 corpus
(`gates/gate_0_1.sh`). The protocol is in `oracle/PROTOCOL.md`, the `parse_dump` schema in
`oracle/PARSE_DUMP.md`.

**Reference environment.** Java's output depends on the JVM's environment (under a `de_DE`
locale it prints `98,2% typed` instead of `98.2% typed`), so every Java reference run (golden
runs, oracle servers, every Java-vs-Rust comparison) uses `child_env()` of
`gates/lib/run_reference.py`: `LANG=LC_ALL=C.UTF-8`, `TZ=UTC`, a minimal `PATH`, nothing inherited
from the caller, and the pinned JVM flags of the same file. Clients refuse a server whose
ready-line environment differs from `GOLDEN_JVM_ENV` (`oracle/oracle_client.py`;
`oracle/PROTOCOL.md`, "Environment"). Further rules for every comparison with Java:

- Oracle servers run with `-Xmx1536m`. A request that runs out of memory is retried once on a
  fresh server with `-Xmx3g`, and every retry is listed.
- Results that involve `StackOverflowError` or "too deep recursion" depend on the JIT state.
  They are depth-sensitive and reported separately, and the fuzzer caps nesting depth.
- A rebuilt oracle jar is ground truth again only after `gates/gate_0_1.sh` passes with it.

### 4.2 Unit corpus

Closure's Java tests are recorded **at runtime**, not parsed statically:

1. A recording hook is added to `CompilerTestCase`, `IntegrationTestCase` and
   `CompilerTypeTestCase` by a patch in `oracle/patches/` that applies to `test/` only.
2. The Java suite runs with the hook enabled. Every `test(...)`, `testSame(...)`,
   `testError(...)` and `testWarning(...)` call writes one record to
   `corpus/unit/records/<TestClass>.jsonl.gz`. Each record contains:
   - the inputs: externs and sources, including all chunks;
   - the harness flags (`enableNormalize`, `enableTypeCheck`, `enableComputeSideEffects`, the
     language mode, the repetition count, `compareJsDoc`, ...);
   - a reflective dump of the `CompilerOptions` fields that differ from the defaults;
   - the pass under test (the class from `getProcessor()`, plus a dump of its primitive, enum and
     String fields; fields that cannot be represented are listed in `unrepresentable`);
   - the expected result (source or diagnostics) and the comparison mode.
3. `CompilerTestCase` compares **ASTs** (`isEquivalentTo`, `assertNode`), not strings, and so does
   the Rust harness: it parses the expected source and compares structurally, including JSDoc
   when `compareJsDoc` is set.

The records replay green through a JSON-driven Java harness, and the Rust harness in
`crates/testing` replays every record natively (`gates/unit_rust.sh`). `gates/gate_0_2.sh` runs
the Java replay and also measures the corpus itself (criteria (a)-(e) in its header): the record
count against the hook's call count, the replay's coverage against the original suite's, whether
a no-op of each pass makes its records fail, and how many records hold values the corpus cannot
represent. The corpus does not meet all of them yet: the post-call assertions of some test
methods are not classified, more than 3% of the records are excluded or unrepresentable, and in
some passes and pass groups fewer than 90% of the records fail under the no-op. The committed
baseline `gates/gate_0_2_ratchet.json` lists that state by test method, record and pass, and the
gate's ratchet (`gates/gate_0_2.sh --ratchet`) fails when the corpus gets worse than it.
`corpus/unit/FORMAT.md`, `RECORDING.md`, `HARNESS.md`, `REPLAY.md` and `DSL.md` describe the
format, the recording, both harnesses and the per-pass replay parameters.

Tests that exercise Java-internal APIs (`Node`, `JSType`, graph classes, ...) and do not use these
harnesses are not recorded; they are ported as ordinary Rust unit tests next to the code
(`corpus/unit/RUST_UNIT_TESTS.md`).

### 4.3 The corpus is committed

The unit corpus, the D2 case list and the golden metadata are committed to git. Every change to
`corpus/`, `gates/` or `oracle/` is a separate commit that says why.

### 4.4 Real-world differential corpus (D2)

Real-world JS inputs from permissively licensed sources: popular npm packages (ESM and CJS), the
Closure Library, the test262 `test/language` files that the Java parser accepts, and Closure's own
runtime libraries and externs. Whole programs that ship with their own test suites are also
included: for these, the output must both match Java and pass the program's tests.

Each input runs under every option profile that applies to it (`corpus/d2/profiles.json`):

- `WHITESPACE_ONLY`, `SIMPLE`, `ADVANCED`, and `ADVANCED` with `--jscomp_error=*` and type
  checking;
- `--language_out` set to `ECMASCRIPT5`, `ECMASCRIPT_2015` and `ECMASCRIPT_NEXT`;
- `--formatting=PRETTY_PRINT`; `--create_source_map`;
- two chunk configurations (a chain and a fan-out) for cases with two or more inputs.

`gates/d2_rust.py` runs the Rust CLI on every (case, profile) pair and compares exit code, stdout,
stderr and every output file with the golden Java results, byte for byte and without
normalization (`gates/README_d2_rust.md`). The argv of a pair is built only by
`gates/lib/case_args.py`: profile flags, then case flags, then `--externs`, then `--js`, then
`--chunk`, then the output flag (`corpus/d2/PROFILES.md`).

**Dropped pairs.** A pair leaves the corpus only if Java:

- crashes (an internal compiler error, or exit 254 from an uncaught exception);
- times out after 180 s;
- produces trivial ADVANCED output (empty output and zero diagnostics); or
- references a missing file.

A Java crash is not reference behaviour, so a fuzz program on which Java crashes is not compared
either. Pairs that end in compile errors (including the exit 127 error cap) stay, as
diagnostics-only comparisons. For a whole program, the test requirement applies to a profile only
if Java's own output passes the program's tests in that profile (`corpus/d2/WHOLE_PROGRAM.md`).

`scripts/fetch_d2.sh` reproduces the inputs from
`corpus/d2/sources.lock.json`; `corpus/d2/FORMAT.md`, `PROFILES.md`, `WHOLE_PROGRAM.md` and
`JAVA_FAILURES.md` describe the cases, the profiles and the pairs Java itself cannot compile.

### 4.5 Unseen inputs

The unit and D2 corpora are fixed, so a port could in principle fit them without being faithful
in general. Fidelity on inputs the port was never tuned on is shown with:

- **differential fuzzing** against Java (§4.6): generated programs and mutated D2 inputs, under
  random option profiles;
- **large real-world inputs outside the D2 corpus** include the ONLYOFFICE spreadsheet editor's
  two-chunk browser build and the three.js, d3, fabric and lodash module graphs and bundles.
  The benchmarks compare generated JavaScript, diagnostics and source maps byte for byte with
  Java, including the editor's renaming reports. [Benchmark workloads](../bench/README.md)

A mismatch from either is a fidelity bug, handled like a D2 failure: it is minimized, fixed and
kept as a regression test (`fuzz/findings/`, `crates/cli/tests/data/fuzz_regressions/`).

### 4.6 Fuzzing

`fuzz/` contains a seeded grammar-based JS program generator (its programs must be accepted by
the Java parser), a mutator over D2 inputs, an AST-level minimizer and a driver. Each generated
program is compiled by Java and by Rust under a random option profile; a mismatch is minimized
automatically (delta debugging at the AST level) and kept as a reproduction. `fuzz/DESIGN.md`
describes the crates. `gates/gate_0_3.sh` checks the fuzzer itself: the Java parser accepts its
programs, the programs reach on average at least 60% of the `DefaultPassConfig` passes (pass-entry
counters, averaged per program), the passes they make effective cover at least 85% of the passes
effective on D2 (`fuzz/DESIGN.md`, "Reach measurement"), and a one-hour driver run finishes without
harness crashes.

### 4.7 Source maps, determinism and performance

- **Source maps (D5):** the `sourcemap` profile and every chunked case compare the `.map` files
  byte for byte with the D2 runner.
- **Determinism (D6):** the output may not depend on the run or the thread count; iteration order
  is always deterministic (§5, §8).
- **Performance (D7):** `bench/` pins real projects; `scripts/run_bench.py` compiles each with
  both compilers, each compile in a fresh process, and reports wall-clock time and peak RSS. The
  benchmarks also compare both compilers' output byte for byte (`bench/README.md`).
- **`--debug`:** `gates/debug_gate.py check` compiles the same benchmark jobs with `--debug` (pseudo
  and numbered names kept readable, which shows generated-name numbering that the default renaming
  hides) with the Rust CLI and compares every output with the reference jar's. It keeps the jar's
  results per reference and makes them again when the jar or a job's inputs change.

## 5. Structure: the Rust mirrors the Java

- **Structure mirrors Java.** Rust modules follow the Java packages and files, and Rust functions
  keep the Java names (snake_case) and control flow, so every Rust function can be diffed against
  its Java method. Each ported function carries `// port: <JavaClass>#<method>`.
- **AST:** an arena with `NodeId` handles. Each node holds parent, first child, next and previous
  sibling, mirroring Rhino's `Node`. The Node API keeps Java's method names (`get_first_child`,
  `replace_with`, `detach`, `add_child_to_front`, ...), so pass code ports line by line.
- **Types:** `JSType` and friends live in arenas with IDs (`TypeId`, `ScopeId`, `VarId`,
  `ColorId`); class hierarchies become enums or traits.
- **Strings:** JS string values are WTF-16 (lone surrogates survive). Identifiers are interned.
- **Collections:** deterministic iteration only. `IndexMap`/`IndexSet` stand for
  `LinkedHashMap`/`LinkedHashSet`. Where Java output depends on `HashMap`/`HashSet` iteration
  order, Java's exact order is ported (§8).
- **Compiler state:** the Java `Compiler` object is split only as far as the borrow checker
  requires, keeping Java's field and method names.
- **Performance work** may leave the Java structure where the output stays byte-identical; each
  such divergence is marked in the code and listed in
  [`crates/DESIGN.md`, "Performance divergences"](../crates/DESIGN.md#performance-divergences).

The port follows the order in which Java runs: core types and the Node API, the parser (checked
with `parse_dump`) and the code printer, the compiler and the unit-test harness, then the passes
in `DefaultPassConfig` order. `crates/DESIGN.md` gives the detailed Java-to-Rust mapping.

## 6. Enforced invariants

`gates/ci.sh` enforces:

1. `unsafe_code` is forbidden in every crate (`#![forbid(unsafe_code)]` or the workspace lint).
2. `cargo fmt --check` and `cargo clippy -D warnings`.
3. `std::collections::HashMap` and `HashSet` are banned in `crates/` through
   `clippy::disallowed_types`. Use `IndexMap`/`IndexSet`, or a Java-order map where output
   depends on it.
4. No `#[ignore]`, skip lists or pass-rate allowlists in tests. A failing test stays failing
   until it is fixed.
5. Every tracked Rust file under `crates/` starts with the license notice of the code it
   translates (`scripts/license_headers.py --check`; `--apply` writes the headers and
   `LICENSES/headers.tsv`). Code translated from OpenJDK (GPL-2.0 with the Classpath exception)
   is kept in files of its own (`*_jdk.rs`), as is code translated from Closure's Rhino-derived
   MPL-1.1 / GPL-2.0-or-later files inside a port of its Apache-2.0 code (`*_rhino.rs`).
6. The unit corpus counts the tests pin and the docs quote are those of the corpus
   (`scripts/unit_corpus_counts.py --check`; without `--check` it rewrites them). The tests take
   them from `crates/testing/tests/data/corpus_counts.tsv` and `record_counts.tsv` (records per
   kind, API and class, descriptors and their cases, CompilerOptions fields; the script counts
   them with Python's `json` module, independently of the Rust reader), and
   `corpus/unit/RECORDING.md` and `crates/testing/README.md` quote some of them.
7. The Java stack frames of the reference's own classes that the CLI prints are those of the
   reference jar's line tables (`crates/cli/tools/java_frames.py --check`, skipped without the jar;
   without `--check` it rewrites `crates/cli/src/java_frames.rs`).

## 7. Porting a change

1. Read the Java source being ported, and every Java method it calls that is not ported yet.
2. Port it faithfully, keeping the control flow and the names. Do not redesign or "improve".
3. Run the unit records of the touched pass or class and the relevant D2 profiles. If any fail,
   compare with the Java oracle (per-pass dumps, `parse_dump`) until they match.
4. Run `gates/ci.sh`, and `gates/full.sh` (CI, the D2 runner and the unit-record runner) before
   merging. No unit record or D2 pair that passed before may regress: `gates/unit_ratchet.json`
   and `gates/d2_ratchet.json` hold the passing sets.

## 8. Known exact-match hazards

- **JS strings are UTF-16.** Lone surrogates must survive every step. Lengths, indexing and
  `charCodeAt` folding operate on UTF-16 code units. See `serialization/Wtf8.java` for how Java
  encodes these.
- **Number to string:** `rhino/dtoa` is ported exactly. Numbers are parsed exactly the way Java
  does, including `Double.parseDouble` edge cases on hex, octal and BigInt literals.
- **Regex:** `jscomp/regex` (`RegExpTree`) is ported faithfully. The `regex` crate is never used
  to evaluate JS regex semantics.
- **Ordering:** Java's `String.hashCode` is deterministic, so Java output can silently depend on
  the iteration order of a `HashMap` or `HashSet` keyed by `String`. At output-affecting sites
  the port reproduces Java's exact `HashMap` iteration order (hash spreading, table resizing,
  bucket order; `closure_rhino::java_lang::hash_map`).
- **Integer overflow:** Java `int` wraps silently. Use `wrapping_*` operations where the Java
  code depends on wrapping.
- **Exceptions used for control flow** become `Result` values, never panics.
- **Messages:** diagnostic message text, including formatting via `base/format`, must match the
  Java text exactly.
- **Name generation:** `RenameVars`, `RenameProperties` and `CrossChunk*` depend on generator
  state and on the order passes run in. That order comes from `DefaultPassConfig` and
  `PhaseOptimizer` (including loop passes and their convergence rules) and is ported exactly.

## 9. Syncing with upstream

closure-rs follows upstream Closure Compiler: upstream changes are ported, and the pin (§1) moves
forward.

**Syncs target npm releases only.** The pin moves from one upstream release to a later one, and
only to a release that is published on npm as a `google-closure-compiler` version (upstream tag
`vYYYYMMDD` = npm `YYYYMMDD.0.0`), never to an unreleased master commit, so closure-rs always
matches a compiler users can install. A registry tag is the upstream release
tag; the one older row, `bb8c8e7` (release `v20261005`), is named by its commit and stays because
the closure-self D2 inputs are read from its checkout (`corpus/d2/FORMAT.md`, "Sources").

**The sync command.** `scripts/upstream_sync.py <tag>` does the mechanical part of a sync, on the
checkout it is run from (a branch for the sync, also a git worktree):

```sh
python3 scripts/upstream_sync.py --list                    # the steps
python3 scripts/upstream_sync.py v20261201 --dry-run       # what each step would do
mkdir -p build/logs && setsid nohup python3 scripts/upstream_sync.py v20261201 \
  > build/logs/upstream-sync.log 2>&1 &                     # the whole sync, detached
python3 scripts/upstream_sync.py v20261201 --from unit-record   # resume at a step
python3 scripts/upstream_sync.py v20261201 --only flags,license-headers
```

Every step first checks whether its result is already there and then only says so, so the command
can be repeated or resumed at any step. A reference that exists (checkout, jar, oracle, recording
workspace, golden results) is verified, never rebuilt or moved. The sync's own outputs go to the
work directory `build/upstream-sync/<tag>/` of the main checkout (`--work DIR` moves it).
`--jobs N` sets the parallelism of the Bazel builds, the recording and the D2 runs;
`--unit-classes A,B` records, installs and replays only some test classes and `--d2-sample N` runs
the D2 worklist on a sample (partial runs, for trying the command out).

| Step | What it does | Uses |
|---|---|---|
| `resolve` | the tag's commit (GitHub) and its npm version; refuses a tag that is not on npm; picks the base reference (the registry's default, `--base`) | |
| `registry` | adds the reference's row to `scripts/references.tsv`, with its own paths | |
| `fetch` | the reference checkout | `scripts/fetch_reference.sh` |
| `jar` | builds the uberjar with Bazel (copying the base's `MODULE.bazel.lock` when `MODULE.bazel` is unchanged), installs it read-only and pins its sha256 | `oracle/REFERENCE.md` |
| `npm-check` | downloads the npm release: is its JS wrapper unchanged since the base release (its bundled `externs/` and `contrib/` are listed apart), is its `contrib/` the reference checkout's (which `npm/closure-rs` packs), and does `google-closure-compiler-java`'s `compiler.jar` have the reference jar's entries (all but the two version-stamp classes)? | |
| `oracle` | the oracle jar | `oracle/build.sh` |
| `resources` | the jar resources, the Java-side resource fixtures (the parser's `crates/parsing/tests/fixtures/parser_runner_config.txt` included) and the upstream sources the port embeds verbatim (`crates/parsing/src/ParserConfig.properties`), each checked against the reference source | `crates/resources/tools/sync_from_jar.py`, `GenResourceFixtures.java`, `crates/parsing/tools/GenParserRunnerConfig.java` |
| `flags` | `scope/flags.txt` and the npm types | `scope/gen_flags.py`, `scripts/gen_npm_types.mjs` |
| `cli-fixtures` | the CLI's fixtures from the reference jar, listing what changed: the CLI goldens (the standard cases of every flag of the jar's flag list), the exception goldens, the option setups (one for every boolean flag no hand-written setup uses) and the Java stack frames the CLI prints (`crates/cli/src/java_frames.rs`, from the jar's line tables) | `crates/cli/tools/generate_golden.py`, `generate_exception_golden.py`, `generate_setup.py`, `java_frames.py` |
| `fixtures` | the test fixtures that hold the reference's output, listing what changed: the CLI regression cases of fuzzing fixes, the sourcemap crate's fixtures and the CodePrinter fixtures; a set that is not current is first checked against the base reference, which should reproduce it | `crates/cli/tools/generate_fuzz_regressions.py`, `crates/sourcemap/tools/generate_fixtures.py`, `crates/jscomp/tools/generate_printer_fixtures.py` |
| `port-data` | the data the port makes from the bundled resources with its own compiler and checks in: the typed externs data and the CLI's BUNDLE module runtime, each through the test that compares it; it needs the port to build and runs again after porting (below) | `CLOSURE_RS_REGENERATE_TYPED_EXTERNS=1 cargo test -p closure-jscomp --lib typed_externs_data_is_current`, `CLOSURE_RS_UPDATE_BUNDLE_RUNTIME=1 cargo test -p closure-cli --lib bundle_runtime_matches_compiler` |
| `license-headers` | the headers' upstream commit | `scripts/license_headers.py` |
| `worklist` | `porting-worklist.md`: the upstream commits, every changed file with its diff stat and the Rust files ported from it (`LICENSES/headers.tsv`), changed tests with their record files; `upstream.diff` | |
| `unit-ws` | the recording workspace | `scripts/unit_make_recording_ws.sh` |
| `unit-jars` | the recording jars, into the work directory | `scripts/unit_bazel_build.sh` |
| `unit-record` | records every test class against the new reference, into the work directory | `scripts/unit_record_all.sh` |
| `unit-install` | copies the new records into `corpus/unit/records` (the old ones stay in the work directory) and regenerates what derives from them: the CompilerOptions fixtures of the new reference (`corpus/unit/options_defaults.json`, `crates/jscomp/tests/data/compiler_options_*.json`), then the corpus counts the tests pin and the docs quote (`crates/testing/tests/data/corpus_counts.tsv` and `record_counts.tsv`, `corpus/unit/RECORDING.md`, `crates/testing/README.md`) | `scripts/unit_derive_expected_pipeline.py`, `scripts/unit_options_defaults.sh`, `scripts/unit_corpus_counts.py` |
| `unit-worklist` | replays the records with the Rust runner and maps the unit ratchet across the re-recording: regressed, lost, gone-upstream and new records (`unit-worklist.json`) | `unit_replay`, `scripts/unit_ratchet_rebase.py` |
| `d2-golden` | the D2 golden results of the new jar, next to the older ones | `gates/lib/golden_all.py` |
| `d2-validate` | the final D2 corpus from them (`cases.jsonl`, `JAVA_FAILURES.md`, ...) | `corpus/d2/validate/` |
| `d2-worklist` | the release binary against the new golden results, and the D2 ratchet rebased across them (`d2-worklist.txt`) | `gates/d2_rust.py run`, `check --rebase` |
| `switch-default` | only with `--only switch-default`: moves the registry's `default` row and rewrites the texts that name the default reference (tag, commit, jar sha256, npm version); sections that report measurements, such as the README's performance tables, keep the reference they were measured with | |

The long steps are the jar (a cold Bazel build), the recording (one JVM per test class) and the D2
golden run; all three resume where they stopped. The command ends with what is left, the part
that needs judgement:

1. Port the Java changes (§7) from `porting-worklist.md` and `upstream.diff`: the Rust files, the
   unit descriptors of new record classes (then `scripts/unit_corpus_counts.py` for the descriptor
   counts), the Rust ports of new tests in classes without records.
   A change to a pass that `crates/jscomp/src/pass_gates.rs` gates, or to what its trigger means,
   must re-check that pass's gate; `CLOSURE_RS_PASS_GATES=verify gates/d2_rust.py run ...` checks
   every gate on the D2 corpus (the runner passes that one variable on to the binary).
2. Triage `unit-worklist.json` and `d2-worklist.txt`: what the new reference breaks before the
   port, and what a new Java behaviour (a crash fixed or added upstream) changes in the corpora.
3. Verify as in §4: `--only port-data` again when the port changed the type system, typed scope
   creation, the bundled externs or the runtime libraries (stale typed externs data does not change
   the output, but every typed compile then types the bundled externs again; `gates/ci.sh` fails
   while either file is stale), `--only license-headers` again for newly ported files,
   `gates/ci.sh`, the new ratchets (`gates/unit_rust.sh --update`, `gates/d2_rust.py`),
   `gates/gate_0_1.sh` with `CLOSURE_RS_REF=<tag>` (the oracle against the jar), the gate 0.2
   ratchet (below), targeted probes for the upstream changes and a differential fuzz run against
   the new reference, whose Java crashes are then replayed under both references (below).
4. `--only switch-default`, then read its diff.

Until `--only switch-default`, the registry's default row on the sync branch still names the old
reference, so every script that reads the registry uses the old reference unless
`CLOSURE_RS_REF=<tag>` selects the new one. `gates/d2_rust.py`, `scripts/run_bench.py` and
`gates/debug_gate.py` print the reference they use and warn while the registry lists a newer one
than its default (`scripts/paths.py`, `selection()`); they do not switch on their own, so that
every script and the ratchets, which name their reference, agree.

**Gate 0.2 in a sync.** A sync passes the gate 0.2 ratchet; the strict criteria (a)-(e) are
reported but do not decide (§4.2). The gate reads the records, descriptors and
`corpus/unit/postcall/` of its checkout (the main one; `CLOSURE_RS_ROOT` names a worktree), the
pristine upstream tests of the reference (`REF_SRC`, so `CLOSURE_RS_REF=<tag>` until
`--only switch-default`) and the recording the records come from, which the sync leaves in its
work directory:

```sh
u=$PWD/build/upstream-sync/<tag>/unit
export CLOSURE_RS_REF=<tag> UNIT_JARS_DIR=$u/jars UNIT_RECORDING_STATS=$u/recording/stats UNIT_TEST_CLASSES=$u/all_test_classes.txt
setsid nohup gates/gate_0_2.sh --ratchet > build/logs/gate_0_2.log 2>&1 &
```

It exits 0 when the ratchet holds and 1 when it fails, and then lists what got worse: a replay
failure; a criterion that passed before and fails now; a test method whose post-call assertions
are not classified (a new upstream test is classified in `corpus/unit/postcall/`,
`corpus/unit/FORMAT.md`); an excluded or unrepresentable record the baseline does not list; a
(d) pass or group that newly falls below 90%, or a listed one whose rate drops by more than the
tolerance in the script's header. Baseline entries that no longer fail are listed as resolved,
those upstream deleted as gone; neither fails the ratchet. `gates/gate_0_2.sh --update-baseline`
(with the same variables) then drops them from `gates/gate_0_2_ratchet.json` and keeps what
improved; it never takes in a new failure. The updated baseline goes into the sync's pull
request. `--update-baseline --grow` takes the current state as the baseline and lists every
addition; it is for a loss the pull request explains, not for a new test that can be classified.

**The fuzz run in a sync.** The differential fuzz run (§4.6) does not compare a program on which
Java crashes; the driver keeps it as `build/fuzz/java-crashes/<seed>-<index>-<profile>/` (its
files and `origin.txt`, whose second line is the program's exact flag list).
`scripts/fuzz_java_crashes.py --seed <seed>` replays the run's kept crashes through the CLI of
the previous and of the new reference jar, each with its profile and flags, and reports per
program whether it crashes under both jars, only one, or neither. The jars default to the
registry row before the selected reference and the selected one (`CLOSURE_RS_REF=<tag>` until
`--only switch-default`; `--old` and `--new` take a tag or a jar). It exits 0 when every program
crashes under both; a crash the new reference added or fixed goes into the pull request.

**The reference registry.** `scripts/references.tsv` lists every pinned reference: per tag its
commit, the uberjar's sha256 (`-` until the jar is built and pinned), and its paths relative to
the main checkout: the checkout (`src`), the recording workspace (`recording_ws`), the uberjar
(`jar`) and the oracle jar (`oracle_jar`). Its `default` row names the reference everything uses.
`scripts/paths.sh`, `paths.py` and `paths.mjs` read the registry of their own checkout (so a
branch decides its default) and resolve `$CLOSURE_RS_REF=<tag>` (default: the `default` row) to
`REF_TAG`, `REF_COMMIT`, `REF_JAR_SHA256`, `REF_GOLDEN_TAG` (`ref-<sha8>`), `REF_SRC`,
`REF_RECORDING_WS`, `REF_JAR` and `ORACLE_JAR`; `bash scripts/paths.sh`, `python3 scripts/paths.py`
and `node scripts/paths.mjs` print them. Every script that fetches, builds, records or runs the
reference takes these values, and the fuzz crates read the same registry (`fuzz/references.rs`).

References live **alongside** each other: a new reference gets its own row and its own paths
(`reference/closure-compiler-<tag>`, `reference/closure-compiler-<tag>-recording`,
`build/reference-<tag>/`, `build/oracle-<tag>/`; the D2 golden results are keyed by the jar's
sha256 anyway), so the old reference's checkout, jars, recording workspace and golden results stay
usable until the sync is finished. `scripts/fetch_reference.sh` refuses to move an existing
checkout to another commit, `scripts/unit_make_recording_ws.sh` only deletes the registry's
recording workspace of the selected tag, and `oracle/build.sh` refuses a reference whose jar
sha256 is not pinned. `gates/d2_rust.py check --rebase` and `scripts/unit_ratchet_rebase.py`
compare a ratchet across the reference change, pair by pair and record by record.

By hand, a sync (each step names the scripts the command runs):

1. Adds the new reference to `scripts/references.tsv` (the version notes in `README.md`,
   `npm/closure-rs/README.md`, `oracle/REFERENCE.md` and the license headers' upstream version
   follow when it becomes the default) and fetches it
   (`CLOSURE_RS_REF=<tag> scripts/fetch_reference.sh`).
2. Builds the new reference jar (`oracle/REFERENCE.md`), pins its sha256 in the registry, builds
   the oracle (`oracle/build.sh`), and re-runs `gates/gate_0_1.sh`.
3. Regenerates what is derived from the reference: `scope/flags.txt` (`scope/gen_flags.py`), the
   npm types (`scripts/gen_npm_types.mjs`), the jar resources
   (`crates/resources/tools/sync_from_jar.py "$REF_JAR" "$REF_SRC"`, which keeps the license
   header of `jar_contents.rs`), the CLI's fixtures and Java stack frames (`crates/cli/tools/`:
   `generate_golden.py`, `generate_exception_golden.py`, `generate_setup.py`, `java_frames.py`),
   the other Java-derived test fixtures (`crates/cli/tools/generate_fuzz_regressions.py`,
   `crates/sourcemap/tools/generate_fixtures.py`, `crates/jscomp/tools/generate_printer_fixtures.py`),
   the unit corpus (`corpus/unit/RECORDING.md`, `scripts/unit_record_all.sh`, whose outputs
   `UNIT_JARS_DIR`, `UNIT_RECORDS_DIR` and `UNIT_RECORDING_DIR` can move), the CompilerOptions
   fixtures (`scripts/unit_options_defaults.sh`), then the counts the tests pin and the docs quote
   (`scripts/unit_corpus_counts.py`) and the D2 golden results (`gates/lib/golden_all.py`, then
   `corpus/d2/validate/scan_golden.py`, `wp_test.py` and `finalize.py`).
4. Ports the Java diff between the old and the new pin (§7), regenerates the data the port makes
   (the typed externs data and the BUNDLE runtime, as the `port-data` step does) and refreshes the
   license headers (`scripts/license_headers.py --apply`).
5. Verifies the result as in §4: every unit record and D2 pair that matched before still matches
   (`scripts/unit_ratchet_rebase.py`, `gates/d2_rust.py check --rebase`) and the gate 0.2
   ratchet holds (above), then moves the registry's `default` row to the new tag.
   `unit_ratchet_rebase.py` exits 1 for a record that is still recorded and no longer passes
   (regressed), or whose method is still recorded but no longer makes that call (lost); the records
   of a test method the new recording no longer has (upstream removed or renamed it) are listed as
   gone upstream and do not fail it. The first npm
   release after the sync starts a new major version, `<YYYYMMDD>.0.0`
   ([README: Versioning](../README.md#versioning)).
