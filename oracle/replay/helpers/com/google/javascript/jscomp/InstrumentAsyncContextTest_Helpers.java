/*
 * closure-rs unit-corpus helper (corpus/unit/DSL.md "helper"). The holder class and the nested
 * class declaration `GetProcessor extends CompilerTestCase` are generated. Copied VERBATIM
 * (re-indented only) from test/com/google/javascript/jscomp/InstrumentAsyncContextTest.java
 * (closure-compiler commit 6915e90):
 *   - the holder fields instrumentAwait and normalizeClasses, lines 50-51 (restored from
 *     testFields by the DSL "outer" list; getProcessor and the lambda read them);
 *   - getProcessor, lines 105-122 (a PhaseOptimizer of two or three makePassFactory lambdas;
 *     makePassFactory is the inherited CompilerTestCase helper).
 * The test's setUp (lines 95-103) and getOptions (lines 124-129) affect only harness fields,
 * options, instrumentAwait and normalizeClasses, which come from the record.
 * DSL name: InstrumentAsyncContextTest_Helpers.GetProcessor
 */
package com.google.javascript.jscomp;

final class InstrumentAsyncContextTest_Helpers {
  private boolean instrumentAwait = true;
  private boolean normalizeClasses = false;

  private final class GetProcessor extends CompilerTestCase {
    @Override
    protected CompilerPass getProcessor(Compiler compiler) {
      PhaseOptimizer optimizer = new PhaseOptimizer(compiler, null);
      optimizer.addOneTimePass(
          makePassFactory(
              "injectTranspilationRuntimeLibraries",
              (c) ->
                  new InjectTranspilationRuntimeLibraries(
                      compiler, /* shouldInstrumentAsyncContext= */ true)));
      if (normalizeClasses) {
        optimizer.addOneTimePass(makePassFactory("es6NormalizeClasses", Es6NormalizeClasses::new));
      }
      optimizer.addOneTimePass(
          makePassFactory(
              "instrumentAsyncContext",
              (c) -> new InstrumentAsyncContext(compiler, instrumentAwait)));
      return optimizer;
    }
  }
}
