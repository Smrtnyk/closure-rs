// The Java side of crates/jscomp/tests/data/printer/ (crates/jscomp/tools/generate_printer_fixtures.py
// runs it): for each request (one JSON object per line: name, content or path, destination and the
// options below), parses the code as the oracle's parse dump does, dumps the AST and prints it with
// CodePrinter in every configuration of CONFIGS, and writes the fixture (gzip JSON) to destination.
// Options: custom_factory, original_names, lone_original_name, wrap_root, source_numbers,
// source_stub, consumer_edges, manual_typed, manual_printer (characters, numbers, other, undefined).
//   javac -cp oracle.jar:closure-compiler.jar -d CLASSES PrinterGolden.java
//   java -Xmx2g -Xss64m -cp CLASSES:oracle.jar:closure-compiler.jar \
//     com.google.javascript.jscomp.PrinterGolden REQUESTS
package com.google.javascript.jscomp;
import com.google.gson.*;
import com.google.common.collect.ImmutableList;
import com.google.javascript.rhino.*;
import com.google.javascript.jscomp.parsing.parser.FeatureSet;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.zip.GZIPOutputStream;

public final class PrinterGolden {
  static final String[] CONFIGS = {"compact", "line_break", "cut_40", "map_all", "map_symbols", "single_quotes", "ascii", "utf8", "latin1", "trusted", "untrusted", "strict", "original_names", "es5", "es2015", "es2019", "pretty", "pretty_map_all", "pretty_cut_40", "pretty_line_break", "quote_keywords", "type_summary", "pretty_single_quotes_latin1", "comments", "pretty_comments", "gents", "es3", "uncut_map", "map_path", "builder_pretty", "builder_line_break", "utf16", "utf16be", "utf16le", "ijs_keywords", "types", "pretty_types", "output_types", "licenses"};
  static final class ProbeLicenseTracker implements CodePrinter.LicenseTracker {
    final java.util.LinkedHashSet<String> licenses=new java.util.LinkedHashSet<>();
    public void trackLicensesForNode(Node n) { if(n.getJSDocInfo()!=null && n.getJSDocInfo().getLicense()!=null)licenses.add(n.getJSDocInfo().getLicense()); }
    public com.google.common.collect.ImmutableSet<String> emitLicenses(){return com.google.common.collect.ImmutableSet.copyOf(licenses);}
  }
  static Node manualSourceNumbers(SourceFile source) {
    Node root=IR.script();
    for(int[] spec:new int[][]{{1,0,1,7},{1,0,1,9},{1,0,0,9},{0,0,1,9},{100,0,1,9},{-1,0,1,9},{1,100,1,9},{1,0,100,9},{1,1,1,9}}) {
      Node n=IR.number(spec[3]);n.setStaticSourceFile(source);n.setLinenoCharno(spec[0],spec[1]);n.setLength(spec[2]);root.addChildToBack(IR.exprResult(n));
    }
    Node object=IR.objectlit();for(String key:new String[]{"9007199254740991","9007199254740992","9223372036854775808","000","0","","42","name"})object.addChildToBack(IR.stringKey(key,IR.number(0)));
    root.addChildToBack(IR.exprResult(object));return root;
  }
  static Node manualPrinterAst(String kind) {
    if(kind.equals("undefined"))return new Node(Token.UNDEFINED_TYPE);
    if(kind.equals("characters")) {
      Node root=IR.script();StringBuilder all=new StringBuilder();for(int c=0;c<=0x7f;c++)all.append((char)c);for(int c:new int[]{0x80,0xff,0x100,0x2028,0x2029,0xd7ff,0xd800,0xdbff,0xdc00,0xdfff,0xe000,0xffff})all.append((char)c);
      root.addChildToBack(IR.exprResult(IR.string(all.toString())));
      root.addChildToBack(IR.exprResult(new Node(Token.REGEXP,IR.string(all.toString()))));
      root.addChildToBack(IR.exprResult(new Node(Token.TEMPLATELIT,Node.newTemplateLitString(all.toString(),all.toString()))));
      return root;
    }
    Node root=IR.script();
    if(kind.equals("numbers")) {
      for(double d:new double[]{-0.0,Double.MIN_VALUE,Math.nextUp(Double.MIN_VALUE),Double.MIN_NORMAL,Math.nextDown(Double.MIN_NORMAL),Double.MAX_VALUE,0.01,0.1,-0.1,1000000000000.0,0x1.0p63,0x1.0p64,0x1.fffffffffffffp62,4294967295.0,0.0000000001})root.addChildToBack(IR.exprResult(Double.doubleToRawLongBits(d)<0?IR.neg(IR.number(-d)):IR.number(d)));
      return root;
    }
    Node optional=IR.name("optional");optional.putBooleanProp(Node.OPT_ES6_TYPED,true);optional.setDeclaredTypeExpression(TypeDeclarationsIR.numberType());
    Node name=IR.name("declaredFn");name.putProp(Node.GENERIC_TYPE_LIST,new Node(Token.GENERIC_TYPE_LIST,Node.newString(Token.GENERIC_TYPE,"T")));
    Node fn=new Node(Token.FUNCTION,name,IR.paramList(optional),IR.empty());fn.setDeclaredTypeExpression(TypeDeclarationsIR.voidType());root.addChildToBack(fn);
    Node cast=new Node(Token.CAST,IR.add(IR.name("left"),IR.number(1)));
    JSDocInfo.Builder doc=JSDocInfo.builder();doc.recordType(new JSTypeExpression(Node.newString("number"),"manual"));cast.setJSDocInfo(doc.build());root.addChildToBack(IR.exprResult(cast));
    Node host=IR.name("SHADOW");host.setClosureUnawareShadow(IR.root(IR.script(IR.exprResult(IR.call(IR.name("PRESERVE"),IR.function(IR.name(""),IR.paramList(),IR.block()))))));root.addChildToBack(IR.exprResult(host));
    Node body=new Node(Token.NAMESPACE_ELEMENTS,new Node(Token.EXPORT,new Node(Token.DECLARE,IR.var(IR.name("nested")))));
    root.addChildToBack(new Node(Token.NAMESPACE,IR.getprop(IR.name("outer"),"inner"),body));
    return root;
  }
  static Node manualTypedAst() {
    Node root=new Node(Token.SCRIPT);
    java.util.ArrayList<Node> types=new java.util.ArrayList<>();
    types.add(TypeDeclarationsIR.stringType()); types.add(TypeDeclarationsIR.numberType());
    types.add(TypeDeclarationsIR.booleanType()); types.add(TypeDeclarationsIR.anyType());
    types.add(TypeDeclarationsIR.voidType()); types.add(TypeDeclarationsIR.namedType("pkg.Type"));
    types.add(TypeDeclarationsIR.arrayType(TypeDeclarationsIR.unionType(TypeDeclarationsIR.stringType(),TypeDeclarationsIR.numberType())));
    types.add(TypeDeclarationsIR.parameterizedType(TypeDeclarationsIR.namedType("Map"), java.util.List.of(TypeDeclarationsIR.stringType(),TypeDeclarationsIR.numberType())));
    java.util.LinkedHashMap<String,Node> properties=new java.util.LinkedHashMap<>();
    properties.put("field",TypeDeclarationsIR.numberType());properties.put("untyped",null);
    types.add(TypeDeclarationsIR.recordType(properties));
    java.util.LinkedHashMap<String,Node> required=new java.util.LinkedHashMap<>(), optional=new java.util.LinkedHashMap<>();
    required.put("x",TypeDeclarationsIR.stringType());optional.put("y",TypeDeclarationsIR.booleanType());
    types.add(TypeDeclarationsIR.functionType(TypeDeclarationsIR.voidType(),required,optional,"rest",TypeDeclarationsIR.arrayType(TypeDeclarationsIR.anyType())));
    int i=0;for(Node type:types) { Node name=IR.name("v"+(i++));name.setDeclaredTypeExpression(type);root.addChildToBack(IR.var(name,IR.string("text"))); }
    Node interfaceName=IR.name("Interface");
    interfaceName.putProp(Node.GENERIC_TYPE_LIST,new Node(Token.GENERIC_TYPE_LIST,Node.newString(Token.GENERIC_TYPE,"T"),Node.newString(Token.GENERIC_TYPE,"U")));
    Node indexName=IR.name("key");indexName.setDeclaredTypeExpression(TypeDeclarationsIR.stringType());
    Node index=new Node(Token.INDEX_SIGNATURE,indexName);index.setDeclaredTypeExpression(TypeDeclarationsIR.numberType());
    Node call=new Node(Token.CALL_SIGNATURE,IR.paramList(IR.name("arg")));call.setDeclaredTypeExpression(TypeDeclarationsIR.booleanType());
    Node construct=new Node(Token.CALL_SIGNATURE,IR.paramList());construct.putBooleanProp(Node.CONSTRUCT_SIGNATURE,true);construct.setDeclaredTypeExpression(TypeDeclarationsIR.namedType("Interface"));
    Node field=Node.newString(Token.MEMBER_VARIABLE_DEF,"field");field.putBooleanProp(Node.OPT_ES6_TYPED,true);field.setDeclaredTypeExpression(TypeDeclarationsIR.stringType());
    Node members=new Node(Token.INTERFACE_MEMBERS);for(Node member:java.util.List.of(index,call,construct,field))members.addChildToBack(member);
    root.addChildToBack(new Node(Token.INTERFACE,interfaceName,new Node(Token.INTERFACE_EXTENDS,TypeDeclarationsIR.namedType("Base"),TypeDeclarationsIR.namedType("Other")),members));
    Node generic=Node.newString(Token.GENERIC_TYPE,"T");generic.addChildToBack(TypeDeclarationsIR.namedType("Base"));
    Node className=IR.name("Class");className.putProp(Node.GENERIC_TYPE_LIST,new Node(Token.GENERIC_TYPE_LIST,generic));
    Node cls=new Node(Token.CLASS,className,IR.empty(),new Node(Token.CLASS_MEMBERS));
    cls.putProp(Node.IMPLEMENTS,new Node(Token.INTERFACE_EXTENDS,TypeDeclarationsIR.namedType("Interface"),TypeDeclarationsIR.namedType("Other")));root.addChildToBack(cls);
    root.addChildToBack(new Node(Token.ENUM,IR.name("Enum"),new Node(Token.ENUM_MEMBERS,IR.name("A"),IR.name("B"))));
    Node alias=Node.newString(Token.TYPE_ALIAS,"Alias");alias.addChildToBack(TypeDeclarationsIR.namedType("pkg.Type"));root.addChildToBack(alias);
    root.addChildToBack(new Node(Token.NAMESPACE,IR.name("Namespace"),new Node(Token.NAMESPACE_ELEMENTS,new Node(Token.DECLARE,IR.var(IR.name("value"))))));
    return root;
  }
  static void attachLoneOriginalNames(Node node) {
    if(node.isName()&&!node.getString().isEmpty())node.setOriginalName("original_"+(char)0xd800+"_"+node.getString());
    for(Node child=node.getFirstChild();child!=null;child=child.getNext())attachLoneOriginalNames(child);
  }
  static void attachOriginalNames(Node node) {
    if ((node.isName() && !node.getString().isEmpty()) || node.isGetProp() || node.isStringKey() || node.isMemberFunctionDef()) {
      node.setOriginalName("before_"+node.getString());
    }
    for (Node child=node.getFirstChild();child!=null;child=child.getNext()) attachOriginalNames(child);
  }
  static void dumpOriginalNames(Node node, JsonObject json) {
    if (node.getOriginalName()!=null) json.add("original_name", ParseDump.jsString(node.getOriginalName()));
    JsonArray children=json.getAsJsonArray("children"); int i=0;
    for (Node child=node.getFirstChild();child!=null;child=child.getNext()) dumpOriginalNames(child, children.get(i++).getAsJsonObject());
  }
  static void dumpComments(Node node, JsonObject json) throws Exception {
    JsonObject props=json.getAsJsonObject("props");
    if (node.getJSDocInfo()!=null) {
      java.lang.reflect.Method documentation=JSDocInfo.class.getDeclaredMethod("isDocumentationIncluded");documentation.setAccessible(true);
      props.getAsJsonObject("JSDOC_INFO").addProperty("$documentation_included",(Boolean)documentation.invoke(node.getJSDocInfo()));
    }
    for (String prop : java.util.List.of("NON_JSDOC_COMMENT", "TRAILING_NON_JSDOC_COMMENT")) {
      NonJSDocComment c=prop.equals("NON_JSDOC_COMMENT")?node.getNonJSDocComment():node.getTrailingNonJSDocComment();
      if(c==null) continue;
      JsonObject out=new JsonObject();out.add("contents",ParseDump.jsString(c.getCommentString()));
      out.add("start",ParseDump.pos(c.getStartPosition()));out.add("end",ParseDump.pos(c.getEndPosition()));
      out.addProperty("ends_as_line_comment",c.isEndingAsLineComment());out.addProperty("is_inline",c.isInline());
      props.add(prop,out);
    }
    JsonArray children=json.getAsJsonArray("children");int i=0;
    for(Node child=node.getFirstChild();child!=null;child=child.getNext()) dumpComments(child,children.get(i++).getAsJsonObject());
    Node[] sideNodes={node.getDeclaredTypeExpression(),(Node)node.getProp(Node.GENERIC_TYPE_LIST),(Node)node.getProp(Node.IMPLEMENTS),node.getClosureUnawareShadow()};
    String[] keys={"DECLARED_TYPE_EXPR","GENERIC_TYPE","IMPLEMENTS","CLOSURE_UNAWARE_SHADOW"};
    for(int k=0;k<keys.length;k++)if(sideNodes[k]!=null)dumpComments(sideNodes[k],props.getAsJsonObject(keys[k]));
  }
  static JsonObject consumerEdges() throws Exception {
    Class<?> compact=Class.forName("com.google.javascript.jscomp.CodePrinter$CompactCodePrinter");
    java.lang.reflect.Constructor<?> constructor=compact.getDeclaredConstructors()[0];constructor.setAccessible(true);
    CodeConsumer cc=(CodeConsumer)constructor.newInstance(false,2,false,SourceMap.DetailLevel.ALL,null);
    cc.add("a=");cc.notePreferredLineBreak();cc.add("b");cc.maybeLineBreak();
    java.lang.reflect.Method code=compact.getSuperclass().getDeclaredMethod("getCode");code.setAccessible(true);
    String printed=(String)code.invoke(cc);
    java.lang.reflect.Method mappings=compact.getSuperclass().getDeclaredMethod("getSourceMappings",String.class);mappings.setAccessible(true);
    JsonObject result=new JsonObject();result.add("source",ParseDump.jsString(printed));
    if(mappings.invoke(cc,printed)!=null)throw new AssertionError("unmapped consumer returned mappings");
    result.add("mappings",JsonNull.INSTANCE);
    String lone="file_"+(char)0xd800;
    SourceMap map=SourceMap.Format.V3.getInstance();
    map.setPrefixMappings(java.util.List.of(new SourceMap.PrefixLocationMapping("dummy.js",lone)));
    map.setWrapperPrefix("prefix_"+(char)0xdfff+"\n");map.addSourceFile("dummy.js",lone);
    Node node=IR.number(1);node.setStaticSourceFile(SourceFile.fromCode("dummy.js","1"));node.setLinenoCharno(1,0);
    map.addMapping(node,new com.google.debugging.sourcemap.FilePosition(0,0),new com.google.debugging.sourcemap.FilePosition(0,1));
    StringBuilder json=new StringBuilder();map.appendTo(json,lone);result.addProperty("source_map_utf16",json.toString());return result;
  }
  public static void main(String[] args) throws Exception {
    PrintStream nul = new PrintStream(OutputStream.nullOutputStream());
    int parsed=0,failed=0;
    for (String line : Files.readAllLines(Path.of(args[0]))) {
      JsonObject req = JsonParser.parseString(line).getAsJsonObject();
      String name=req.get("name").getAsString();
      String code=req.has("content") ? req.get("content").getAsString() : Files.readString(Path.of(req.get("path").getAsString()));
      String destination=req.get("destination").getAsString();
      OracleRunner runner=new OracleRunner(new String[]{"--language_in=UNSTABLE"},new ByteArrayInputStream(new byte[0]),nul,nul);
      CompilerOptions parseOptions=runner.createOptionsForParseDump();
      parseOptions.setParseJsDocDocumentation(com.google.javascript.jscomp.parsing.Config.JsDocParsing.INCLUDE_ALL_COMMENTS);
      SourceFile source=SourceFile.fromCode(name,code);
      Compiler compiler=new Compiler(nul); compiler.init(ImmutableList.of(),ImmutableList.of(),parseOptions);
      CompilerInput input=new CompilerInput(source,false);
      Node parsedRoot=compiler.runInCompilerThread(()->input.getAstRoot(compiler));
      Node root=parsedRoot;
      if(!compiler.getErrors().isEmpty()) { System.err.println(name+": "+compiler.getErrors()); failed++; continue; }
      if(req.has("manual_typed")) root=manualTypedAst();
      if(req.has("source_numbers")) root=manualSourceNumbers(source);
      if(req.has("source_stub"))root=manualSourceNumbers(SourceFile.builder().withPath(name).setIsStubSourceFileForAlreadyProvidedInput().build());
      if(req.has("manual_printer")) root=manualPrinterAst(req.get("manual_printer").getAsString());
      if(req.has("wrap_root")) { if(root.getParent()!=null)root.detach(); root=new Node(Token.ROOT,root); }
      if(req.has("original_names")) attachOriginalNames(root);
      if(req.has("lone_original_name")) attachLoneOriginalNames(root);
      JsonObject fixture=new JsonObject(); fixture.addProperty("name",name);fixture.add("code",ParseDump.jsString(code));
      JsonObject dump=new JsonObject();dump.addProperty("schema","closure-rs/parse_dump/2");JsonObject ast=ParseDump.node(root,0);dumpOriginalNames(root,ast);dumpComments(root,ast);dump.add("ast",ast);fixture.add("dump",dump); if(req.has("custom_factory"))fixture.addProperty("custom_factory",true);
      if(req.has("source_stub"))fixture.addProperty("source_stub",true);
      if(req.has("consumer_edges"))fixture.add("consumer_edges",consumerEdges());
      JsonObject outputs=new JsonObject();
      String[] configs=CONFIGS;
      for(String config:configs) {
        CompilerOptions options=new CompilerOptions();
        switch(config) {
          case "types":options.setPreserveTypeAnnotations(true);break;
          case "pretty_types":options.setPreserveTypeAnnotations(true);options.setPrettyPrint(true);break;
          case "pretty":options.setPrettyPrint(true);break;
          case "pretty_map_all":options.setPrettyPrint(true);options.setAlwaysGatherSourceMapInfo(true);break;
          case "pretty_cut_40":options.setPrettyPrint(true);options.setLineLengthThreshold(40);options.setAlwaysGatherSourceMapInfo(true);break;
          case "pretty_line_break":options.setPrettyPrint(true);options.setLineBreak(true);break;
          case "pretty_single_quotes_latin1":options.setPrettyPrint(true);options.setPreferSingleQuotes(true);options.setOutputCharset(StandardCharsets.ISO_8859_1);break;
          case "quote_keywords":options.setQuoteKeywordProperties(true);break;
          case "comments":options.setPreserveNonJSDocComments(true);break;
          case "pretty_comments":options.setPrettyPrint(true);options.setPreserveNonJSDocComments(true);break;
          case "gents":options.setGentsMode(true);options.setPreserveNonJSDocComments(true);options.setPreserveTypeAnnotations(true);break;
          case "es3":options.setOutputFeatureSet(FeatureSet.ES3);break;
          case "uncut_map":options.setLineLengthThreshold(0);options.setAlwaysGatherSourceMapInfo(true);break;
          case "map_path":options.setSourceMapOutputPath("out.map");break;
          case "utf16":options.setOutputCharset(StandardCharsets.UTF_16);break;
          case "utf16be":options.setOutputCharset(StandardCharsets.UTF_16BE);break;
          case "utf16le":options.setOutputCharset(StandardCharsets.UTF_16LE);break;
          case "ijs_keywords":options.setQuoteKeywordProperties(true);options.setIncrementalChecks(CompilerOptions.IncrementalCheckMode.GENERATE_IJS);options.setPreserveTypeAnnotations(false);break;
          case "line_break":options.setLineBreak(true);break;
          case "cut_40":options.setLineLengthThreshold(40);options.setAlwaysGatherSourceMapInfo(true);break;
          case "map_all":options.setAlwaysGatherSourceMapInfo(true);options.setSourceMapDetailLevel(SourceMap.DetailLevel.ALL);break;
          case "map_symbols":options.setAlwaysGatherSourceMapInfo(true);options.setSourceMapDetailLevel(SourceMap.DetailLevel.SYMBOLS);break;
          case "single_quotes":options.setPreferSingleQuotes(true);break;
          case "ascii":options.setOutputCharset(StandardCharsets.US_ASCII);break;
          case "utf8":options.setOutputCharset(StandardCharsets.UTF_8);break;
          case "latin1":options.setOutputCharset(StandardCharsets.ISO_8859_1);break;
          case "trusted":options.setTrustedStrings(true);break;
          case "untrusted":options.setTrustedStrings(false);break;
          case "original_names":options.setUseOriginalNamesInOutput(true);break;
          case "es5":options.setOutputFeatureSet(FeatureSet.ES5);break;
          case "es2015":options.setOutputFeatureSet(FeatureSet.ES2015);break;
          case "es2019":options.setOutputFeatureSet(FeatureSet.ES2019);break;
        }
        CodePrinter.Builder builder=new CodePrinter.Builder(root).setCompilerOptions(options).setTagAsStrict(config.equals("strict")).setTagAsTypeSummary(config.equals("type_summary"));
        if(config.equals("builder_pretty")) builder.setPrettyPrint(true);
        if(config.equals("builder_line_break")) builder.setLineBreak(true);
        if(req.has("custom_factory")) {
          builder.setCodeGeneratorFactory((format,cc)->new CodeGenerator(cc,options) {
            @Override protected void add(Node n,Context context) {
              if(n.isName() && !n.hasChildren() && n.getString().equals("special")) add("renamed");
              else super.add(n,context);
            }
          });
        }
        if(config.equals("output_types"))builder.setOutputTypes(true).setTypeRegistry(new com.google.javascript.rhino.jstype.JSTypeRegistry(null));
        ProbeLicenseTracker tracker=new ProbeLicenseTracker();if(config.equals("licenses"))builder.setLicenseTracker(tracker);
        CodePrinter.SourceAndMappings printed;
        try { printed=builder.buildWithSourceMappings(); }
        catch (RuntimeException | Error e) {JsonObject error=new JsonObject();error.addProperty("threw",e.getClass().getName());error.addProperty("message",e.getMessage());outputs.add(config,error);continue;}
        JsonObject result=new JsonObject();result.add("source",ParseDump.jsString(printed.source));
        if(config.equals("licenses")){JsonArray licenses=new JsonArray();for(String license:tracker.emitLicenses())licenses.add(ParseDump.jsString(license));result.add("licenses",licenses);}
        if(printed.mappings!=null) {
          SourceMap map=SourceMap.Format.V3.getInstance();for(SourceMap.Mapping mapping:printed.mappings)map.addMapping(mapping);
          StringBuilder json=new StringBuilder();map.appendTo(json,"out.js");result.addProperty("map",json.toString());
        }
        outputs.add(config,result);
      }
      fixture.add("outputs",outputs);
      try(OutputStream out=new GZIPOutputStream(Files.newOutputStream(Path.of(destination)))) { out.write(fixture.toString().getBytes(StandardCharsets.UTF_8)); }
      parsed++;if(parsed%100==0)System.out.println("parsed="+parsed+" rejected="+failed);
    }
    System.out.println("DONE parsed="+parsed+" rejected="+failed);
  }
}
