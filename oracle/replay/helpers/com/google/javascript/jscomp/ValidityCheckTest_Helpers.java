/*
 * closure-rs unit-corpus helper (corpus/unit/DSL.md "helper"). Copied from
 * test/com/google/javascript/jscomp/ValidityCheckTest.java (closure-compiler commit ab8910a):
 *   fields otherPass, checkTypeInformation:   lines 40-41, VERBATIM.
 *   getProcessor(Compiler):                   lines 53-61, VERBATIM (minus @Override, line 52);
 *                                             its anonymous class is ValidityCheckTest$1.
 *   class bodies of the anonymous CompilerPass instances the tests assign to otherPass, VERBATIM:
 *     OtherPass2  = ValidityCheckTest$2,  testUnnormalizeNodeTypes,                                   lines 67-75;
 *     OtherPass3  = ValidityCheckTest$3,  testUnnormalized,                                           lines 90-93;
 *     OtherPass4  = ValidityCheckTest$4,  testConstantAnnotationMismatch,                             lines 108-118;
 *     OtherPass5  = ValidityCheckTest$5,  testMissingColorFailsWhenOptimizationColorsActive,          lines 165-172;
 *     OtherPass6  = ValidityCheckTest$6,  testMissingJSTypeFailsBeforeColors,                         lines 186-193;
 *     OtherPass7  = ValidityCheckTest$7,  testUnallowableScriptFeatureFails,                          lines 205-211;
 *     OtherPass8  = ValidityCheckTest$8,  testMissingScriptFeatureForAstNodeFails,                    lines 223-230;
 *     OtherPass9  = ValidityCheckTest$9,  testPostTranspilationSkipsScriptFeatureValidation,          lines 244-252;
 *     OtherPass10 = ValidityCheckTest$10, testPostTranspilationStillChecksCompilerAllowableFeatures,  lines 262-271;
 *     OtherPass11 = ValidityCheckTest$11, testHaltingErrorSkipsTypeAndFeatureValidation,              lines 284, 287-296;
 *     OtherPass12 = ValidityCheckTest$12, testSkipNonTranspilationPassesAllowsUndeclaredJscompInVarCheck, lines 306-311;
 *     OtherPass13 = ValidityCheckTest$13, testSkipNonTranspilationPassesAllowsMixedJscompConstness,   lines 323-333.
 * Generated (not from the test):
 *   - the holder class and the OtherPassN class declaration lines;
 *   - lastCompiler/getLastCompiler(): stands in for CompilerTestCase#getLastCompiler() of the test
 *     instance. During CompilerTestCase#testInternal the harness's lastCompiler is exactly the
 *     Compiler passed to getProcessor (also after a multistage serialize/deserialize step, which
 *     reassigns both), so GetProcessor records that compiler here before calling getProcessor
 *     (AggressiveInlineAliasesTest_Helpers precedent);
 *   - GetProcessor: the DSL entry point. It plays the test method's role of assigning otherPass
 *     (the copy of the anonymous class named by the record's testFields.otherPass.object; an
 *     unknown name throws) and checkTypeInformation, then calls the verbatim getProcessor and
 *     delegates process() to it.
 * DSL name: ValidityCheckTest_Helpers.GetProcessor
 */
package com.google.javascript.jscomp;

import com.google.javascript.jscomp.AbstractCompiler.LifeCycleStage;
import com.google.javascript.jscomp.parsing.parser.FeatureSet;
import com.google.javascript.rhino.IR;
import com.google.javascript.rhino.Node;
import com.google.javascript.rhino.Token;
import org.jspecify.annotations.Nullable;

final class ValidityCheckTest_Helpers {

  private @Nullable CompilerPass otherPass = null;
  private boolean checkTypeInformation = false;

  // Generated: see header.
  private Compiler lastCompiler;

  // Generated: see header.
  private Compiler getLastCompiler() {
    return lastCompiler;
  }

  // Generated: DSL entry point, see header.
  private class GetProcessor implements CompilerPass {
    private final CompilerPass delegate;

    private GetProcessor(Compiler compiler, String otherPassClass, boolean checkTypeInformation) {
      lastCompiler = compiler;
      ValidityCheckTest_Helpers.this.checkTypeInformation = checkTypeInformation;
      switch (otherPassClass) {
        case "com.google.javascript.jscomp.ValidityCheckTest$2" -> otherPass = new OtherPass2();
        case "com.google.javascript.jscomp.ValidityCheckTest$3" -> otherPass = new OtherPass3();
        case "com.google.javascript.jscomp.ValidityCheckTest$4" -> otherPass = new OtherPass4();
        case "com.google.javascript.jscomp.ValidityCheckTest$5" -> otherPass = new OtherPass5();
        case "com.google.javascript.jscomp.ValidityCheckTest$6" -> otherPass = new OtherPass6();
        case "com.google.javascript.jscomp.ValidityCheckTest$7" -> otherPass = new OtherPass7();
        case "com.google.javascript.jscomp.ValidityCheckTest$8" -> otherPass = new OtherPass8();
        case "com.google.javascript.jscomp.ValidityCheckTest$9" -> otherPass = new OtherPass9();
        case "com.google.javascript.jscomp.ValidityCheckTest$10" -> otherPass = new OtherPass10();
        case "com.google.javascript.jscomp.ValidityCheckTest$11" -> otherPass = new OtherPass11();
        case "com.google.javascript.jscomp.ValidityCheckTest$12" -> otherPass = new OtherPass12();
        case "com.google.javascript.jscomp.ValidityCheckTest$13" -> otherPass = new OtherPass13();
        default -> throw new IllegalStateException("unknown otherPass class " + otherPassClass);
      }
      delegate = getProcessor(compiler);
    }

    @Override
    public void process(Node externs, Node root) {
      delegate.process(externs, root);
    }
  }

  protected CompilerPass getProcessor(final Compiler compiler) {
    return new CompilerPass() {
      @Override
      public void process(Node externs, Node root) {
        otherPass.process(externs, root);
        (new ValidityCheck(compiler, checkTypeInformation)).process(externs, root);
      }
    };
  }

  // ValidityCheckTest$2 (testUnnormalizeNodeTypes): body lines 67-75.
  private class OtherPass2 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            final Node ifNode = new Node(Token.IF, new Node(Token.TRUE), new Node(Token.EMPTY));
            ifNode.srcrefTree(script);
            root.getFirstChild().addChildToBack(ifNode);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$3 (testUnnormalized): body lines 90-93.
  private class OtherPass3 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            getLastCompiler().setLifeCycleStage(LifeCycleStage.NORMALIZED);
          }
  }

  // ValidityCheckTest$4 (testConstantAnnotationMismatch): body lines 108-118.
  private class OtherPass4 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            Node name = Node.newString(Token.NAME, "x");
            name.putBooleanProp(Node.IS_CONSTANT_NAME, true);
            final Node exprResult = new Node(Token.EXPR_RESULT, name).srcrefTree(script);
            script.addChildToBack(exprResult);
            compiler.reportChangeToEnclosingScope(script);
            compiler.setLifeCycleStage(LifeCycleStage.NORMALIZED);
          }
  }

  // ValidityCheckTest$5 (testMissingColorFailsWhenOptimizationColorsActive): body lines 165-172.
  private class OtherPass5 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            Node untypedExpr = IR.exprResult(IR.number(42)).srcrefTree(script);
            script.addChildToBack(untypedExpr);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$6 (testMissingJSTypeFailsBeforeColors): body lines 186-193.
  private class OtherPass6 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            Node untypedExpr = IR.exprResult(IR.number(42)).srcrefTree(script);
            script.addChildToBack(untypedExpr);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$7 (testUnallowableScriptFeatureFails): body lines 205-211.
  private class OtherPass7 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            NodeUtil.addFeatureToScript(script, FeatureSet.Feature.LET_DECLARATIONS, compiler);
            compiler.setAllowableFeatures(FeatureSet.ES5);
          }
  }

  // ValidityCheckTest$8 (testMissingScriptFeatureForAstNodeFails): body lines 223-230.
  private class OtherPass8 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            Node letDecl = IR.let(IR.name("y"), IR.number(2)).srcrefTree(script);
            script.addChildToBack(letDecl);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$9 (testPostTranspilationSkipsScriptFeatureValidation): body lines 244-252.
  private class OtherPass9 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            compiler.markTranspilationFinished();
            Node script = root.getFirstChild();
            Node letDecl = IR.let(IR.name("y"), IR.number(2)).srcrefTree(script);
            script.addChildToBack(letDecl);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$10 (testPostTranspilationStillChecksCompilerAllowableFeatures): body lines 262-271.
  private class OtherPass10 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            compiler.setAllowableFeatures(FeatureSet.ES5);
            compiler.markTranspilationFinished();
            Node script = root.getFirstChild();
            Node letDecl = IR.let(IR.name("y"), IR.number(2)).srcrefTree(script);
            script.addChildToBack(letDecl);
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$11 (testHaltingErrorSkipsTypeAndFeatureValidation): lines 284, 287-296.
  private class OtherPass11 implements CompilerPass {
          private final DiagnosticType haltingError =
              DiagnosticType.error("JSC_TEST_HALTING", "Halting test error");

          @Override
          public void process(Node externs, Node root) {
            AbstractCompiler compiler = getLastCompiler();
            Node script = root.getFirstChild();
            script.addChildToBack(IR.exprResult(IR.number(42)).srcrefTree(script));
            NodeUtil.addFeatureToScript(script, FeatureSet.Feature.LET_DECLARATIONS, compiler);
            compiler.setAllowableFeatures(FeatureSet.ES5);
            compiler.report(JSError.make(script, haltingError));
            compiler.reportChangeToEnclosingScope(script);
          }
  }

  // ValidityCheckTest$12 (testSkipNonTranspilationPassesAllowsUndeclaredJscompInVarCheck): lines 306-311.
  private class OtherPass12 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            Compiler compiler = getLastCompiler();
            compiler.getOptions().setSkipNonTranspilationPasses(true);
            compiler.setLifeCycleStage(LifeCycleStage.NORMALIZED);
          }
  }

  // ValidityCheckTest$13 (testSkipNonTranspilationPassesAllowsMixedJscompConstness): lines 323-333.
  private class OtherPass13 implements CompilerPass {
          @Override
          public void process(Node externs, Node root) {
            Compiler compiler = getLastCompiler();
            compiler.getOptions().setSkipNonTranspilationPasses(true);
            Node script = root.getFirstChild();
            Node constJscomp = IR.name("$jscomp");
            constJscomp.putBooleanProp(Node.IS_CONSTANT_NAME, true);
            script.addChildToBack(IR.exprResult(constJscomp).srcrefTree(script));
            compiler.reportChangeToEnclosingScope(script);
            compiler.setLifeCycleStage(LifeCycleStage.NORMALIZED);
          }
  }
}
