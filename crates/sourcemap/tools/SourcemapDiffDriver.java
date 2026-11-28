// The Java side of crates/sourcemap/tests/fixtures/ (crates/sourcemap/tools/generate_fixtures.py
// runs it): reads requests (one JSON object per line: kind parse, generator, edge or map) and writes
// for each the results of the reference jar's com.google.debugging.sourcemap classes. Maps of
// several entries are LinkedHashMaps (ordered(...)), so the key order of the output does not depend
// on the JVM run.
//   javac -cp closure-compiler.jar -d CLASSES SourcemapDiffDriver.java
//   java -Xmx768m -XX:-OmitStackTraceInFastThrow -cp CLASSES:closure-compiler.jar \
//     com.google.debugging.sourcemap.SourcemapDiffDriver REQUESTS OUT
package com.google.debugging.sourcemap;
import com.google.debugging.sourcemap.proto.Mapping.OriginalMapping;
import com.google.gson.*;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.*;

/** Direct reference-class oracle, independent of Rust and the compiler pipeline. */
public final class SourcemapDiffDriver {
  static final Gson GSON = new GsonBuilder().disableHtmlEscaping().serializeNulls().create();
  /** Map.of in insertion order: no null keys or values, as Map.of. */
  static Map<String,Object> ordered(Object... keysAndValues) {
    Map<String,Object> m=new LinkedHashMap<>();
    for(int i=0;i<keysAndValues.length;i+=2)m.put((String)Objects.requireNonNull(keysAndValues[i]),Objects.requireNonNull(keysAndValues[i+1]));
    return m;
  }
  interface Checked { Object run() throws Exception; }
  static Object attempt(Checked f) { try { return f.run(); } catch (Throwable e) { return ordered("error", e.toString()); } }
  static Map<String,Object> mapping(OriginalMapping m) {
    if (m == null) return null;
    Map<String,Object> v=new LinkedHashMap<>();
    v.put("originalFile",m.hasOriginalFile()?m.getOriginalFile():null);
    v.put("lineNumber",m.hasLineNumber()?m.getLineNumber():null);
    v.put("columnPosition",m.hasColumnPosition()?m.getColumnPosition():null);
    v.put("identifier",m.hasIdentifier()?m.getIdentifier():null);
    v.put("precision",m.hasPrecision()?m.getPrecision().getNumber():null);
    return v;
  }
  static List<Integer> pos(FilePosition p) { return List.of(p.getLine(),p.getColumn()); }
  static Object summary(String input, boolean fast) throws Exception {
    SourceMapConsumerV3 c;
    if (fast) c=SourceMapConsumerFactory.parseFast(input);
    else { c=new SourceMapConsumerV3();c.parse(input); }
    Map<String,Object> result=new LinkedHashMap<>();
    result.put("file",c.getFile());result.put("lineCount",c.getLineCount());result.put("sourceRoot",c.getSourceRoot());
    result.put("sources",c.getOriginalSources());result.put("sourcesContent",c.getOriginalSourcesContent());
    result.put("names",attempt(()->c.getOriginalNames()));
    Map<String,Object> extensions=new LinkedHashMap<>();for(var e:c.getExtensions().entrySet())extensions.put(e.getKey(),e.getValue().toString());result.put("extensions",extensions);
    List<List<Object>> visits=new ArrayList<>();
    c.visitMappings((s,n,o,b,e)->visits.add(Arrays.asList(s,n,pos(o),pos(b),pos(e))));result.put("visits",visits);
    Set<List<Integer>> positions=new LinkedHashSet<>();positions.add(List.of(0,0));positions.add(List.of(1,1));
    for(var v:visits){@SuppressWarnings("unchecked") List<Integer> b=(List<Integer>)v.get(3);@SuppressWarnings("unchecked") List<Integer> e=(List<Integer>)v.get(4);
      for(int delta=-1;delta<=2;delta++)positions.add(List.of(b.get(0)+1,b.get(1)+1+delta));
      positions.add(List.of(e.get(0)+1,e.get(1)+1));positions.add(List.of(b.get(0)+2,1));
      if(e.get(0).equals(b.get(0)))positions.add(List.of(b.get(0)+1,(b.get(1)+e.get(1))/2+1));
    }
    int past=visits.isEmpty()?c.getLineCount()+3:((List<Integer>)visits.get(visits.size()-1).get(4)).get(0)+4;
    positions.add(List.of(past,100));
    List<Object> queries=new ArrayList<>();for(var p:positions)queries.add(Arrays.asList(p,attempt(()->mapping(c.getMappingForLine(p.get(0),p.get(1))))));result.put("queries",queries);
    List<Object> reverse=new ArrayList<>();int samples=0;
    for(var v:visits){if(samples++>=10)break;String source=(String)v.get(0);@SuppressWarnings("unchecked") List<Integer> o=(List<Integer>)v.get(2);List<Object> ms=new ArrayList<>();for(var m:c.getReverseMapping(source,o.get(0),o.get(1)))ms.add(mapping(m));reverse.add(Arrays.asList(source,o,ms));}result.put("reverse",reverse);
    result.put("regenerated",attempt(()->regenerate(input,c.getFile(),0,0,"")));
    result.put("offset",attempt(()->regenerate(input,c.getFile(),2,7,"wrap😀\n  ")));
    return result;
  }
  static String regenerate(String input,String file,int line,int column,String prefix) throws Exception {var g=new SourceMapGeneratorV3();g.mergeMapSection(line,column,input);g.setWrapperPrefix(prefix);StringBuilder out=new StringBuilder();g.appendTo(out,file);return out.toString();}
  static String str(JsonObject o,String key){var v=o.get(key);return v==null||v.isJsonNull()?null:v.getAsString();}
  static int integer(JsonObject o,String key){return o.get(key).getAsInt();}
  static FilePosition position(JsonElement v){var a=v.getAsJsonArray();return new FilePosition(a.get(0).getAsInt(),a.get(1).getAsInt());}
  static Object script(JsonArray ops) throws Exception {var g=new SourceMapGeneratorV3();List<Object> outputs=new ArrayList<>();for(var raw:ops){var op=raw.getAsJsonObject();switch(str(op,"op")){
    case "mapping":g.addMapping(str(op,"source"),str(op,"symbol"),position(op.get("original")),position(op.get("start")),position(op.get("end")));break;
    case "offset":g.setStartingPosition(integer(op,"line"),integer(op,"column"));break;
    case "prefix":g.setWrapperPrefix(str(op,"value"));break;
    case "content":g.addSourcesContent(str(op,"source"),str(op,"value"));break;
    case "root":g.setSourceRoot(str(op,"value"));break;
    case "reset":g.reset();break;
    case "validate":g.validate(true);break;
    case "extension":Object value=switch(str(op,"type")){case "string"->str(op,"value");case "int"->integer(op,"value");default->new Gson().fromJson(str(op,"value"),JsonElement.class);};g.addExtension(str(op,"name"),value);break;
    case "remove":g.removeExtension(str(op,"name"));break;
    case "append":StringBuilder out=new StringBuilder();g.appendTo(out,str(op,"name"));outputs.add(out.toString());break;
    case "index":List<SourceMapSection> sections=new ArrayList<>();for(var s:op.getAsJsonArray("sections")){var so=s.getAsJsonObject();sections.add(str(so,"type").equals("URL")?SourceMapSection.forURL(str(so,"value"),integer(so,"line"),integer(so,"column")):SourceMapSection.forMap(str(so,"value"),integer(so,"line"),integer(so,"column")));}StringBuilder index=new StringBuilder();g.appendIndexMapTo(index,str(op,"name"),sections);outputs.add(index.toString());break;
    default:throw new IllegalArgumentException("Unknown operation");
  }}return outputs;}
  static char[] units(JsonArray a){char[] units=new char[a.size()];for(int i=0;i<a.size();i++)units[i]=(char)a.get(i).getAsInt();return units;}
  static Object edges(JsonObject record) throws Exception {StringBuilder out=new StringBuilder();int value=integer(record,"value");Base64VLQ.encode(out,value);String encoded=out.toString();Base64VLQ.CharIterator iterator=new Base64VLQ.CharIterator(){int i=0;public boolean hasNext(){return i<encoded.length();}public char next(){return encoded.charAt(i++);}};return ordered("encoded",encoded,"decoded",Base64VLQ.decode(iterator),"base64",Base64.base64EncodeInt(value),"escaped",Util.escapeString(record.has("units")?new String(units(record.getAsJsonArray("units"))):str(record,"text")));}


  static Object normalize(Object value) {
    if(value instanceof String text){for(int i=0;i<text.length();i++){char c=text.charAt(i);if(Character.isHighSurrogate(c)&&i+1<text.length()&&Character.isLowSurrogate(text.charAt(i+1))){i++;continue;}if(Character.isSurrogate(c)){List<Integer> units=new ArrayList<>();for(int j=0;j<text.length();j++)units.add((int)text.charAt(j));return ordered("$utf16",units);}}return text;}
    if(value instanceof Map<?,?> map){for(var key:map.keySet()){if(key instanceof String&&!(normalize(key) instanceof String)){List<Object> entries=new ArrayList<>();for(var entry:map.entrySet())entries.add(Arrays.asList(normalize(entry.getKey()),normalize(entry.getValue())));return ordered("$entries",entries);}}Map<Object,Object> normalized=new LinkedHashMap<>();for(var entry:map.entrySet())normalized.put(entry.getKey(),normalize(entry.getValue()));return normalized;}
    if(value instanceof Collection<?> values){List<Object> normalized=new ArrayList<>();for(var item:values)normalized.add(normalize(item));return normalized;}
    return value;
  }
  static void emit(Writer out, Map<String,Object> record) throws IOException { out.write(GSON.toJson(normalize(record)));out.write("\n"); }
  static Map<String,Object> meta(SourceMapConsumerV3 c) {
    Map<String,Object> m=new LinkedHashMap<>();m.put("file",c.getFile());m.put("lineCount",c.getLineCount());m.put("sourceRoot",c.getSourceRoot());m.put("sources",c.getOriginalSources());m.put("sourcesContent",c.getOriginalSourcesContent());m.put("names",attempt(()->c.getOriginalNames()));Map<String,Object> ex=new LinkedHashMap<>();for(var e:c.getExtensions().entrySet())ex.put(e.getKey(),e.getValue().toString());m.put("extensions",ex);return m;
  }
  static List<List<Object>> visits(SourceMapConsumerV3 c) {List<List<Object>> v=new ArrayList<>();c.visitMappings((s,n,o,b,e)->v.add(Arrays.asList(s,n,pos(o),pos(b),pos(e))));return v;}
  static void golden(JsonObject record,Writer out) throws Exception {
    String input=str(record,"input"),id=str(record,"id");SourceMapConsumerV3 slow=new SourceMapConsumerV3();slow.parse(input);SourceMapConsumerV3 fast=SourceMapConsumerFactory.parseFast(input);
    Map<String,Object> header=new LinkedHashMap<>();header.put("kind","golden");header.put("part","header");header.put("id",id);header.put("input",input);header.put("expected",ordered("slow",meta(slow),"fast",meta(fast)));emit(out,header);
    List<List<Object>> vs=visits(slow);if(!vs.equals(visits(fast)))throw new AssertionError("Java parsers disagree: "+id);
    for(int i=0;i<vs.size();i+=256)emit(out,ordered("kind","golden","part","visits","id",id,"start",i,"expected",vs.subList(i,Math.min(i+256,vs.size()))));
    Set<List<Integer>> positions=new LinkedHashSet<>();positions.add(List.of(0,0));positions.add(List.of(1,1));
    for(var v:vs){List<Integer> b=(List<Integer>)v.get(3),e=(List<Integer>)v.get(4);for(int delta=-1;delta<=2;delta++)positions.add(List.of(b.get(0)+1,b.get(1)+1+delta));positions.add(List.of(e.get(0)+1,e.get(1)+1));positions.add(List.of(b.get(0)+2,1));if(e.get(0).equals(b.get(0)))positions.add(List.of(b.get(0)+1,(b.get(1)+e.get(1))/2+1));}
    int past=vs.isEmpty()?slow.getLineCount()+3:((List<Integer>)vs.get(vs.size()-1).get(4)).get(0)+4;positions.add(List.of(past,100));List<Object> queries=new ArrayList<>();
    for(var p:positions){Object value=attempt(()->mapping(slow.getMappingForLine(p.get(0),p.get(1))));Object value2=attempt(()->mapping(fast.getMappingForLine(p.get(0),p.get(1))));if(!Objects.equals(value,value2))throw new AssertionError("Java query disagreement");queries.add(Arrays.asList(p,value));if(queries.size()==256){emit(out,ordered("kind","golden","part","queries","id",id,"expected",queries));queries.clear();}}if(!queries.isEmpty())emit(out,ordered("kind","golden","part","queries","id",id,"expected",queries));
    for(int j=0;j<Math.min(10,vs.size());j++){var v=vs.get(j);String source=(String)v.get(0);List<Integer> o=(List<Integer>)v.get(2);Collection<OriginalMapping> ms=slow.getReverseMapping(source,o.get(0),o.get(1));List<Object> chunk=new ArrayList<>();int start=0;for(var m:ms){chunk.add(mapping(m));if(chunk.size()==256){Map<String,Object> r=new LinkedHashMap<>();r.put("kind","golden");r.put("part","reverse");r.put("id",id);r.put("source",source);r.put("original",o);r.put("start",start);r.put("expected",chunk);emit(out,r);start+=chunk.size();chunk.clear();}}if(!chunk.isEmpty()||ms.isEmpty()){Map<String,Object> r=new LinkedHashMap<>();r.put("kind","golden");r.put("part","reverse");r.put("id",id);r.put("source",source);r.put("original",o);r.put("start",start);r.put("expected",chunk);emit(out,r);}}
    emit(out,ordered("kind","golden","part","end","id",id,"visitsCount",vs.size(),"expected",ordered("regenerated",attempt(()->regenerate(input,slow.getFile(),0,0,"")),"offset",attempt(()->regenerate(input,slow.getFile(),2,7,"wrap😀\n  ")))));
  }
  // The JSON envelope encodes UTF-16 surrogates explicitly. It never relies on
  // the platform UTF-8 encoder's replacement policy for Java strings.
  static final class EnvelopeWriter extends FilterWriter {
    EnvelopeWriter(Writer writer) {super(writer);}
    public void write(String s,int start,int length) throws IOException {for(int i=start;i<start+length;i++){char c=s.charAt(i);if(Character.isSurrogate(c))out.write(String.format("\\u%04x",(int)c));else out.write(c);}}
    public void write(int c) throws IOException {if(Character.isSurrogate((char)c))out.write(String.format("\\u%04x",c));else out.write(c);}
    public void write(char[] cs,int start,int length) throws IOException {write(new String(cs,start,length),0,length);}
  }
  public static void main(String[] args) throws Exception {try(var in=Files.newBufferedReader(Path.of(args[0]),StandardCharsets.UTF_8);var out=new EnvelopeWriter(Files.newBufferedWriter(Path.of(args[1]),StandardCharsets.UTF_8))){String line;int count=0;while((line=in.readLine())!=null){JsonObject record=GSON.fromJson(line,JsonObject.class);String kind=str(record,"kind");if(kind.equals("map")){golden(record,out);}else{Object result=switch(kind){case "parse"->ordered("slow",attempt(()->summary(str(record,"input"),false)),"fast",attempt(()->summary(str(record,"input"),true)));case "generator"->attempt(()->script(record.getAsJsonArray("ops")));case "edge"->attempt(()->edges(record));default->throw new IllegalArgumentException(kind);};record.add("expected",GSON.toJsonTree(normalize(result)));out.write(GSON.toJson(normalize(record)));out.write("\n");}count++;}System.out.println(args[1]+": "+count+" reference records");}}
}
