# crates/ design: how Java maps to Rust

These are the conventions of the port (docs/PORTING.md §5). They are deliberately Java-shaped: a
ported function must read line by line like its Java original. When this file and the code
disagree, fix the code.

## 1. Crates and modules

| Crate | Java package | Notes |
|---|---|---|
| `closure-rhino` (`crates/rhino`) | `com.google.javascript.rhino` (+ `rhino/dtoa`) | lowest crate; holds `TypeId` |
| `closure-jstype` (`crates/jstype`) | `com.google.javascript.rhino.jstype`, Rhino type testing helpers, `NominalTypeBuilder`, `JSTypeExpression#evaluate` | depends on rhino |
| `closure-parsing` (`crates/parsing`) | `com.google.javascript.jscomp.parsing` (+ `parsing/parser`) | depends on rhino |
| `closure-jscomp` (`crates/jscomp`) | `com.google.javascript.jscomp` and its subpackages | depends on both |

- One Rust module per Java file, snake_case: `Node.java` -> `node.rs`, `IR.java` -> `ir.rs`,
  `StaticSourceFile.java` -> `static_source_file.rs`. Java subpackages are directories
  (`rhino/jstype/JSType.java` -> `crates/jstype/src/js_type.rs`).
- Java nested classes stay in the file of their outer class (`Node.SideEffectFlags` ->
  `node.rs`, `pub struct SideEffectFlags`).
- **Classes from another package that rhino itself needs** (Java imports them into rhino) are
  ported into rhino under a module named after that package, and the owning crate re-exports
  them instead of porting them again:
  - `jscomp.base.*` (e.g. `Tri`, `JSCompDoubles`, `JSCompObjects`) -> `closure_rhino::jscomp_base`
    (re-exported as `closure_jscomp::base`).
  - `jscomp.colors.*` -> `closure_rhino::jscomp_colors` (re-exported as
    `closure_jscomp::colors`); `Color` is a cheap-clone `Arc` handle to an immutable value with
    Java's structural equality.
  - `jscomp.parsing.parser.util.SourcePosition` and `jscomp.parsing.parser.SourceFile` (needed by
    `NonJSDocComment`) -> `closure_rhino::jscomp_parsing_parser::{util::source_position, source_file}`
    (re-exported by `closure_parsing::parser`; the parsing crate must not keep a second copy).
  - `jscomp.serialization.NodeProperty` (proto enum, values from `TypedAst.proto`) ->
    `closure_rhino::jscomp_serialization::node_property`.
  - `jscomp.parsing.parser.FeatureSet` stays in parsing. Node stores it as an opaque object prop
    (section 4).
- A placeholder for a type that is not ported yet lives in its own module and is replaced in
  place, never duplicated.

## 2. Naming

- Types keep the Java class name verbatim: `JSDocInfo`, `IR`, `QualifiedName`, `JSError`.
- Methods and fields: Java camelCase -> snake_case; an acronym run is one word:
  `getFirstChild` -> `get_first_child`, `getJSDocInfo` -> `get_jsdoc_info`,
  `getJSType` -> `get_jstype`, `isGetProp` -> `is_get_prop`, `toStringTree` -> `to_string_tree`.
- Java enum constants keep their Java spelling: `Token::NAME`, `Prop::IS_PARENTHESIZED`,
  `SourceKind::STRONG`. Java `static final` constants keep SCREAMING_CASE. The crates allow
  `non_camel_case_types` and `clippy::upper_case_acronyms` at crate level for this.
- Overloads: the most-used overload keeps the plain name; each other overload gets a suffix
  naming what differs (`clone_tree()` / `clone_tree_with_type_exprs(bool)`,
  `new_string(s)` / `new_string_with_token(token, s)`). The `// port:` line names the Java
  signature when the name changed: `// port: Node#cloneTree(boolean)`.
- Every ported function, method and test carries `// port: <JavaClass>#<method>` on the line
  above it (tests: `// port: NodeTest#testFoo`). Test names are the Java names in snake_case.

## 3. The Node arena

```rust
pub struct NodeId(NonZeroU32);   // Copy, Eq, Hash, Ord. Java `Node n` -> `n: NodeId`
pub struct Ast { /* dense per-node arrays, never shrink */ }   // owns every node of one compilation
```

- Java object identity is `NodeId` equality: `n == m` means the same node. `@Nullable Node` is
  `Option<NodeId>`.
- **Instance methods** take the arena as their first argument, receiver first so chains read
  like Java: `n.getFirstChild().getNext()` -> `n.get_first_child(ast).unwrap().get_next(ast)`.
  Readers take `&Ast`, mutators take `&mut Ast`. Methods that return the receiver in Java
  (`@CanIgnoreReturnValue Node`) return `NodeId`.
- **Static methods of Node that create nodes** are methods on `Ast`:
  `new Node(Token.BLOCK)` -> `ast.new_node(Token::BLOCK)`, `new Node(t, a)` ->
  `ast.new_node_with_child(t, a)`, `new Node(t, a, b)` -> `ast.new_node_with_children2(t, a, b)`,
  `new Node(t, a, b, c)` -> `ast.new_node_with_children3(t, a, b, c)`,
  `Node.newString(Token.NAME, "x")` -> `ast.new_string_with_token(Token::NAME, "x")`,
  `Node.newNumber(1)` -> `ast.new_number(1.0)`. Static methods that need no arena are
  associated functions on `NodeId` (`NodeId::new_...` is never used for creation).
- `IR` is a unit struct with associated functions taking the arena: `IR.name("x")` ->
  `IR::name(ast, "x")`, `IR.call(target, args...)` -> `IR::call(ast, target, &[args])`
  (Java varargs become slices).
- A node has Java's fields: token, parent, first, next, previous (circular: the first child's
  `previous` is the last child, the last child's `next` is `None`, exactly as Java),
  `lineno_charno`, `length`, `jstype_or_color`, `original_name`, `prop_list_head`, and the
  subclass payload (`NumberNode.number: f64`, `BigIntNode.bigint: Arc<BigInt>`,
  `StringNode.str: JsString`, `TemplateLiteralSubstringNode.{cooked, raw}`). They are stored in
  parallel arrays indexed by `NodeId` (`NodeLinks`, `NodeData`, `NodeCold` and type or color;
  see "Performance divergences"), not in one object. The Java subclass is a `NodeKind` enum
  inside the node data; `getDouble()` on a non-number node panics like Java's
  `ClassCastException`.
- BigInteger is immutable; its node payload uses `Arc<BigInt>` so `cloneNode()` preserves Java's
  BigInteger object identity (`NodeTest#testCloneValues`).
- Nodes are never freed. A detached node keeps its slot and may be re-attached, as in Java.
- Precondition failures (`checkState`, `checkArgument`, `checkNotNull`, casts) panic with the
  Java message text, via the `check_state!` / `check_argument!` / `check_not_null!` macros in
  `jscomp_base` (they format `%s` like Guava). Tests of Java `assertThrows` use
  `std::panic::catch_unwind` or `#[should_panic]`.
- Exceptions used for control flow become `Result` (docs/PORTING.md §8), never panics.

### Java idioms

| Java | Rust |
|---|---|
| `n.getFirstChild()` | `n.get_first_child(ast)` -> `Option<NodeId>` |
| `n.getOnlyChild()`, `getFirstFirstChild()`, `getSecondChild()` | same names, same return types as Java (`NodeId` when Java never returns null by contract, else `Option`) |
| `n.cloneTree()` / `n.cloneNode()` | `n.clone_tree(ast)` / `n.clone_node(ast)` -> new `NodeId` in the same arena |
| `n.replaceWith(m)` | `n.replace_with(ast, m)` |
| `n.detach()` | `n.detach(ast)` -> `NodeId` |
| `parent.addChildToBack(c)` | `parent.add_child_to_back(ast, c)` |
| `n.getBooleanProp(Node.QUOTED_PROP)` | `n.get_boolean_prop(ast, Prop::QUOTED)` (Java's `Node.QUOTED_PROP` aliases are `NodeId::QUOTED_PROP` associated consts) |
| `for (Node c : n.children())` (read only) | `for c in n.children(ast)` (an `Iterator` borrowing `&Ast`) |
| `for (Node c : n.children())` (body mutates the tree) | `let mut it = n.children_cursor(ast); while let Some(c) = it.next(ast) { ... }` (no borrow; fetches `c.next` when `c` is returned, exactly like Java's `SiblingNodeIterator`) |
| `for (Node c = n.getFirstChild(); c != null; c = next) { next = c.getNext(); ... }` | same loop with `let mut c = n.get_first_child(ast); while let Some(cur) = c { let next = cur.get_next(ast); ...; c = next; }` |
| `n.ancestors()` | `n.ancestors(ast)` (iterator) or `n.ancestors_cursor(ast)` (no borrow) |
| `n.toString()`, `n.toStringTree()` | `n.to_string(ast)`, `n.to_string_tree(ast)` -> `String` |

## 4. Properties, side props, JSDoc, types

- `Prop` is a `pub enum` with Java's constants in Java order (`as u8` is Java's `ordinal()`).
- The property list is Java's immutable, shareable linked list:
  `prop_list_head: Option<Arc<PropListItem>>`, `PropListItem { prop_type: u8, value, next }`.
  Sharing (as in `setStaticSourceFileFrom`) is `Arc` sharing; Java `==` on items is
  `Arc::ptr_eq`. Value is `PropValue::Int(i32)` or `PropValue::Object(ObjectProp)`.
- `ObjectProp` is a closed enum of what Java stores there: `NonJSDocComment(Arc<..>)`,
  `JSDocInfo(Arc<JSDocInfo>)`, `StaticSourceFile(Arc<dyn StaticSourceFile>)`,
  `InputId(Arc<InputId>)`, `Node(NodeId)`, `JSType(TypeId)`, and `Opaque(Arc<dyn OpaqueProp>)`
  for objects from crates above rhino (`FeatureSet`). `OpaqueProp: Any + Send + Sync + Display
  + Debug` with `as_any()` for downcasting; Display gives Java's `toString()`.
- `jstype_or_color: Option<JSTypeOrColor>` with `JSTypeOrColor::{JSType(TypeId), Color(Color)}`.
  `TypeId` remains a `u32` arena handle; `Color` is a cheap-clone `Arc` handle to an immutable
  value with Java's structural equality. The whole `jscomp.colors` package lives in
  `closure_rhino::jscomp_colors`, re-exported as `closure_jscomp::colors`. JSType-dependent
  printing and its tests live in closure-jstype.
- Everything inside `Ast` is `Send + Sync` (`Arc`, not `Rc`), so an `Ast` can move to a
  big-stack compiler thread.

## 5. Strings

- **`JsString`** (`js_string.rs`): an immutable WTF-16 string with its `hashCode` cached next
  to the reference to its code units, cheap `Clone`: an interned string is a reference to code
  units the pool keeps for the rest of the process (copied without reference counting), any
  other string is an `Arc<[u16]>`.
  Lone surrogates survive. It has Java `String`'s API on UTF-16 code units: `length()`,
  `char_at(i) -> u16`, `code_point_at`, `substring(b, e)`, `substring_from(b)`, `index_of`,
  `starts_with`, `ends_with`, `is_empty`, `hash_code() -> i32` (Java's `String.hashCode`),
  `compare_to`, `concat`, `From<&str>`, `From<String>`, `PartialEq<str>`/`PartialEq<&str>`,
  `to_string_lossy()`. Ordering is Java's `compareTo` (code-unit lexicographic).
- **Which Java `String` becomes what:** a `String` that is or may become JS source text or a JS
  value (node strings, identifiers, property names, string literal values, qualified names,
  original names, template strings, regexp text) is `JsString`. Every other `String` (file
  names, diagnostic messages, option values, JSON) is Rust `String`/`&str`. If Java indexes a
  string by `charAt`, the Rust value must be a `JsString` (or a local `Vec<u16>`).
- **`JsString` to Rust `String`:** text bound for an output (diagnostic arguments, type strings,
  a source name taken from a JSON string) uses `Display` (`to_string()`, which is
  `charset::utf8_encoded_text`): it writes `?` for an unpaired surrogate, as Java's UTF-8
  streams and `String#getBytes(UTF_8)` do. `to_string_lossy()` (U+FFFD) is only for text that
  never reaches an output, such as a comparison with an ASCII name.
- **Interning (`RhinoStringPool`)**: node strings are interned. `RhinoStringPool::add_or_get`
  returns a `JsString` that is pointer-identical for equal contents (Java's `==` on interned
  strings is `JsString::ptr_eq`). The pool is process-wide, split into independently locked
  shards (see "Performance divergences"), and keeps its strings for the rest of the process.
  `JsString` equality compares contents (pointer fast path), so code never depends on interning
  for correctness, only Java's identity checks do.
- `n.get_string(ast)` returns an owned `JsString` clone (no borrow of the arena is held);
  `n.set_string(ast, s)` takes `impl Into<JsString>` and interns. API that takes a Java
  `String` destined for a node takes `impl Into<JsString>`, so `"x"` literals work.

### Source names that hold unpaired surrogates

Source names are Rust `String`s throughout the port (`SourceFile`, the nodes' source files,
diagnostics, chunks, source maps), so they cannot hold an unpaired surrogate. Only one input can
give a name one: the `path` of a `--json_streams` input written with a JSON escape such as
`\ud800` (command-line arguments and files are decoded with replacement and never yield one). An
input source map's `sources` can hold one too, but Java fails on such a name with an
`InvalidPathException` (exit 254), which is not compared (docs/PORTING.md §4.4, "Dropped pairs").

closure-rs stores such a path as the text Java's UTF-8 streams write for it: each unpaired
surrogate becomes `?`, the encoder's replacement. Diagnostics (text and JSON), the manifest, the
bundle and the chunk dependency file then match Java byte for byte. Two differences from Java
remain:

- The output source map's `sources` entry: Java escapes the surrogate (`"p\ud800.js"`),
  closure-rs writes `"p?.js"`.
- Identity: two paths that differ only in their unpaired surrogates, or in a surrogate and a `?`,
  are two inputs in Java and one name in closure-rs, which stops with an internal error ("already
  exist in chunk").

## 6. Passes, the compiler, and borrowing (contract for jscomp)

- `closure_jscomp::Compiler` owns the `Ast` and implements `Deref<Target = Ast>` and
  `DerefMut`; `pub type AbstractCompiler = Compiler;` keeps Java's type name. Wherever Node API
  wants `&Ast`/`&mut Ast`, pass the compiler: `n.get_next(compiler)`, `n.detach(compiler)`.
  `NodeTraversal` derefs to `Ast` the same way.
- **A pass never stores the compiler.** Java's `private final AbstractCompiler compiler;` field
  is dropped; `CompilerPass::process(&mut self, compiler: &mut AbstractCompiler, externs:
  NodeId, root: NodeId)`, and every method that used `compiler` (or touches nodes) takes
  `compiler: &mut AbstractCompiler` (or `&AbstractCompiler`) as its first argument after
  `self`. All other Java fields stay fields with the same names.
- Callbacks: `NodeTraversal::traverse(compiler, root, &mut callback)`;
  `trait Callback { fn should_traverse(&mut self, t: &mut NodeTraversal, n: NodeId, parent:
  Option<NodeId>) -> bool; fn visit(&mut self, t: &mut NodeTraversal, n: NodeId, parent:
  Option<NodeId>); }`. Inside, `t.get_compiler()` gives `&mut AbstractCompiler`; call it at
  each use instead of binding it across other uses of `t`.
- No borrow conflicts arise because `NodeId` is `Copy` and no node reference outlives a call:
  `compiler.report(JSError::make(compiler, n, &DIAGNOSTIC, &[args]))` compiles (two-phase
  borrow; `make` only reads), and `compiler.report_change_to_enclosing_scope(n)` is a
  `&mut self` method that reads `self`'s own arena.

## 7. Values and collections

- `int` -> `i32` (use `wrapping_*` where Java relies on overflow), `long` -> `i64`,
  `double` -> `f64`, `char` -> `u16`, `byte` -> `i8`, `boolean` -> `bool`,
  `BigInteger` -> `num_bigint::BigInt`.
- `List`/`ArrayList`/`ImmutableList` -> `Vec`; `LinkedHashMap`/`LinkedHashSet` -> `IndexMap`/
  `IndexSet`; `ArrayDeque` -> `VecDeque`; `EnumSet` -> a bitset or `IndexSet`. `HashMap`/
  `HashSet` whose iteration order reaches output port Java's order (docs/PORTING.md §8); std
  `HashMap`/`HashSet` are banned in `crates/`.
- Java interfaces -> traits (`StaticSourceFile`, `StaticScope`, `StaticSlot`, `StaticRef`,
  `StaticSymbolTable`, `ErrorReporter`); default methods stay default methods. Abstract class
  hierarchies -> enums or traits, whichever keeps method bodies line-for-line.
- `toString()` used for output or messages -> `Display` (or `to_string(ast)` for nodes);
  `equals`/`hashCode` -> `PartialEq`/`Eq`/`Hash` with the same fields.
- JDK behaviour that output depends on (`Double.toString`, `String.hashCode`, `Character.isX`,
  `String.format` subsets) is ported once into `closure_rhino::java_lang` and reused; never
  approximate it with Rust's formatting.

## 8. Types (closure-jstype)

- `JSTypeRegistry` owns a never-shrinking `Vec<JSTypeData>` indexed by the existing Rhino
  `TypeId`. A slot contains the six `JSType` fields and `JSTypeKind`, one variant per concrete
  Java class. Kind payloads embed parent field structs; overrides live in their Java module,
  and `super` calls invoke that module's parent implementation directly.
- The receiver-first API uses public extension traits (`JSType`, `ObjectType`, `FunctionType`,
  etc.) because Rust cannot add inherent methods to Rhino's `TypeId`. Import the crate prelude.
  A Java chain becomes `t.to_maybe_function_type(reg).unwrap().get_prototype(reg, ast)`.
- Registry arguments follow the receiver. Readers take `&JSTypeRegistry`; methods that
  allocate or mutate, including transitive and lazy changes, take `&mut JSTypeRegistry`.
  Only pure caches and recursion flags use `Cell`. Node readers/creators then take `&Ast`/
  `&mut Ast`. Registry construction allocates its global name-table `ROOT` in the caller's Ast.
- Properties have stable `PropertyId` handles in a registry arena, preserving shared mutable
  slots. `StaticTypedSlot`/`StaticTypedRef` getters take the registry so `PropertyId`
  can implement them without a detached copy. Template maps use `Arc<TemplateTypeMap>`; pointer identity uses `Arc::ptr_eq`. Union alternate lists also use `Arc<Vec<TypeId>>`
  so reads retain Java immutable-list identity until rebuilding.
  `TypeId` equality is Java object identity; Java type equality and hashing explicitly call
  `EqualityChecker` and the recursive Java hash implementation. Type-keyed structural sets
  retain insertion order and compare Java hashes and equality; identity sets use handles.
- Builders do not borrow the registry; `build(reg, ast)` allocates. Every type is captured by the
  resolver at allocation and completed after constructor fields are set. Definition blocks use
  an explicit `Closer` token and `closer.close(reg, ast)` at the Java block's end.
- The registry owns its error reporter. Testing uses an `Arc<Mutex<TestErrorReporter>>`
  adapter so the fixture can inspect it; reporter handles lock only during individual
  callbacks, allowing recursive type resolution; fixture teardown validates warnings and errors.
  Scope objects are shared `Arc<dyn StaticTypedScope>` when retained by a type.
- `BuiltinTypeInterner` (`builtin_type_interner.rs`): its tables are a field of the registry and its
  methods are registry methods, so that building a union inside it can re-enter
  `createTemplatizedType` (Java's interner holds the registry). Its keys are `TypeId` lists, Java's
  identities.

## Scopes and NodeTraversal (closure-jscomp)

Scopes and vars use `ScopeId` and `VarId` (`Copy + Eq + Hash + Ord`) handles, also exported as
`Scope` and `Var`. Handle equality preserves Java identity within a compiler. The compiler owns
`ScopeArena`, whose scope and var vectors never shrink. `AbstractScopeData<V>` and
`AbstractVarData<S>` contain the common Java fields, while the reusable `AbstractScope` and
`AbstractVar` traits contain each common Java method body exactly once. `TypedScope` and
`TypedVar` (`typed_scope.rs`, `typed_var.rs`) implement the same traits with their own associated
scope and var types and reuse these bodies. Scope.java's parent/depth fields and bodies stay in `scope.rs`; Var.java's
constructor validation and formatting stay in `var.rs`. Rust-only inherent forwarders make the
same methods available on handles without a trait import.

A `SyntacticScopeCreator` with the default redeclaration handler hands a scope out again in a
later pass while the code it was scanned from is unchanged (`syntactic_scope_cache.rs`; see
"Performance divergences"). Within one pass every request still makes a new scope, so handle
identity inside a pass is Java's object identity; across passes a handle may be the same. Code that adds or removes declarations
of an existing scope goes through `declare`, `undeclare`, `declare_internal` or
`clear_vars_internal`, which call `AbstractScope::note_mutation` so that such a scope is not
handed out again.

Metadata readers receive `&AbstractCompiler` and mutators receive `&mut AbstractCompiler`, after
the receiver. Java's `getOwnImplicitSlot` calls `computeIfAbsent`, so `get_own_slot`, `get_var`,
`get_slot`, `get_arguments_var`, and the checks that invoke those methods also receive a mutable
compiler: these lookups preserve Java's lazy implicit-var allocation. `has_own_slot` and
`has_slot` remain pure readers. Variable names use `JsString`. Declaration maps use `IndexMap`
for Java `LinkedHashMap` insertion order, and implicit-variable maps use `BTreeMap` with enum
ordinal order for Java `EnumMap`. Iterable methods return ordered vectors of handles.

Rhino's `StaticScope`, `StaticSlot`, and `StaticRef` traits return references to trait objects,
which arena handles cannot provide. The scope and var handles do not implement those traits; the
equivalent methods exist on the handles with the same names. `typed()` on a syntactic scope
fails with AbstractScope's message, as in Java; `ScopeId::untyped` returns the same handle.

`ScopeCreator::create_scope` takes a mutable compiler, the root node, and an optional parent
handle. Syntactic scope creators and scanners do not store the compiler, following DESIGN §6.
`RedeclarationHandler::on_redeclaration` receives it after the receiver, so a callback can operate
on the compiler-owned arenas. A creator can own or borrow a handler; memoized creators can own
or borrow a delegate. The scanner passes the compiler to NodeUtil's generic `AstContext` LHS
visitor and declares each node immediately in its consumer. This preserves mutations made by a
redeclaration handler before the Java traversal reads the next sibling.

`ScopedName` retains Java's equality over the captured name and scope-root identity, separate
from `VarId` handle equality. `AbstractScope::undeclare` uses that inherited `.equals` behavior.
`Simple` stores its immutable name/root fields, while variable getters read the captured name
from common variable data and the defining scope's root. `hash_code` preserves Java's wrapping
31 formula and `String.hashCode`; the opaque `Object.hashCode` contribution of a node uses its
Rust arena identity. The shared `AbstractVar::get_scope` returns its nullable stored field; `VarId::get_scope`
returns `ScopeId` through the syntactic constructor invariant. Associated scope handles are `'static`, allowing shared variable data to
lend compiler-owned input references without tying handles to a borrow lifetime.

`NodeTraversal` holds `&mut AbstractCompiler` and dereferences to its `Ast`;
`t.get_compiler()` returns that mutable compiler. Callback methods take `&mut NodeTraversal`,
`NodeId`, and `Option<NodeId>` parent exactly as §6 specifies. The stored callback is taken out
before traversal and threaded through recursion, then restored on success or unwind. Builders
can borrow a callback or own the Java Consumer adapter. Scope creators are borrowed or owned.
A scoped implementation returns `Some(self)` from `Callback::as_scoped_callback`, the Rust
counterpart of Java's `instanceof ScopedCallback`; every built-in scoped adapter does so.
The scope stack contains node handles until `get_abstract_scope` requests actual scopes;
that method creates ancestors and the requested scope in Java's order. Entry points retain
Java names with overload suffixes (`traverse_tree`, `traverse_with_scope`, and so on).

Java traversal error boundaries use `catch_unwind(AssertUnwindSafe(..))`. The error composer
preserves Java's node/parent context, position, source line, NULL and MISSING_SOURCE strings,
then invokes `Compiler::throw_internal_error`. Rust-only guards restore the borrowed callback
without changing Java's error wrapping boundaries. Java checkState/checkArgument/checkNotNull
use the rhino macros, including Java messages. Java exceptions caught as control flow remain
`Result`, including JDK numeric parsing helpers used by NodeUtil.

Node predicates consistently receive `&Ast` and `NodeId`; node consumers and `Visitor::visit`
receive a mutable arena and node. The LHS visitor's generic `AstContext` extends this convention
to a compiler context so declarations can update scopes during callbacks. Node-returning
iterables use ordered vectors or iterators, preserving Java's order. Linked maps/sets use
`IndexMap`/`IndexSet`; lookup-only hash maps need no observable bucket order. Nullable entries
remain `Option<NodeId>` where Java can include null. NodeUtil type/color queries take their
registries as trailing arguments because nodes contain handles (§4).

## Performance divergences

Performance work may leave the Java structure where stdout, stderr, output files, source maps and
exit codes stay byte-identical (CI, the unit-record ratchet, the complete D2 corpus and the
benchmark output comparison) and runs stay deterministic (docs/PORTING.md §4.7). Code that still
implements a Java method keeps its `// port:` marker. A divergence carries a short comment, marked
"Rust-only (performance divergence)" or similar, saying what Java does and why the Rust differs,
and is listed here, one line each, to ease upstream syncs (docs/PORTING.md §9). Crate files are
named by crate and file: `jstype/property_map.rs` is `crates/jstype/src/property_map.rs`.

- `jstype/property_map.rs`: `properties` / `known_symbols` are `Arc`, copy-on-write
  (`Arc::make_mut`), so the clones that release the registry borrow are O(1).
- `jscomp/data_flow_analysis.rs` keeps compiler-owned flow states in vectors indexed by
  graph node and edge ID. The graph-annotating analysis entry point supports callers that
  inspect annotations. Small graphs with unique priorities use the priority bits described
  below. Other queues track graph IDs in a membership array.
- `parsing/config.rs`, `js_doc_info_parser.rs`: annotation / suppression / primitive-name maps
  are `Arc`-shared, not copied per JSDoc comment.
- `parsing/parser/scanner.rs` `peek_token_ref_at`: the parser peeks token types and lines by
  reference instead of cloning the token.
- `parsing/parser/scanner.rs`, `keywords.rs`, `line_number_scanner.rs`: the scanner consumes
  owned lookahead tokens, scans UTF-16 slices for comment ends, line breaks and identifier runs,
  and recognizes unescaped keywords before allocating their spelling.
- `parsing/parser/parser.rs` parses left-associative binary operators by precedence. The
  exponentiation, nullish-coalescing and `in` grammar rules keep their own restrictions.
  Identifiers carry the scanner's keyword classification into parsing and lowering.
- `parsing/parser/trees/parse_tree.rs` stores small payloads in the parse tree's `Rc`.
  Tokens box the larger template-literal payload. The tree constructors and typed accessors
  preserve node identity. Rust callers that construct the raw enum variants use their new
  payload types.
- `parsing/ir_factory.rs` selects the validator by node token and advances past discarded
  comments without assembling their text. Closure-unaware ranges retain their comments.
- `parsing/js_doc_token_stream.rs`, `ir_factory.rs`: the JSDoc scanner reads the original
  comment past its opener and retains source ranges for contiguous ASCII words and annotations.
  It materializes the text on request and uses the character reader for normalization and dot
  lookahead.
- `rhino/jscomp_colors/color.rs`: `Color` memoizes its hash code (immutable value).
- `rhino/node.rs` `lookup_property_ref`: the property list is walked by reference.
- `jscomp/serialization/malformed_typed_ast_exception.rs` `DebugParam`, `remove_unused_code.rs`
  unremovable log: messages are formatted only when used (Java formats eagerly).
- `jscomp/reference.rs`, `node_traversal.rs` `get_input_id_of_input`: references share the
  traversal's `InputId` `Arc` instead of copying it after an input lookup.
- `cli/src/main.rs`: the binary uses mimalloc as its global allocator (Java: the JVM's heap);
  faster compiles at the cost of a higher peak memory.
- `Cargo.toml` `[profile.release]`: fat LTO and one codegen unit.
- `scripts/pgo_build.sh`, `.github/workflows/release.yml`: the released binaries are built with a
  profile (PGO) from training compiles of the d3-12, lodash-es, three and fabric-srcmap benchmark
  projects (`scripts/run_bench.py --write-args`; the last one covers a bundle compiled with an
  input source map), for less CPU time. Pushes and pull requests build without
  a profile; the output is the same either way.
- `cli/command_line_runner.rs` embeds the default BUNDLE module runtime. A test recompiles the
  runtime with the current compiler and compares every byte. Custom module resolution uses the
  live supplier. The single-use CLI also skips per-input transpiler map output when there are
  no compiler errors or input maps. Reusable runners retain those maps for callers.
- `jscomp/build.rs`, `parsing/extern_snapshot.rs` and `rhino/node/snapshot.rs`: Cargo parses the
  bundled browser externs on the build host and embeds their syntax trees and JSDoc type trees.
  A compiler using the original resource text and matching parser configuration loads the
  snapshot when it first needs that file. Bundled snapshots use fixed-width node rows and a
  packed string table when their indices fit. The merged snapshot of all of them, which a compile
  normally loads, holds them in columns (`FastBundle`, below).
  Standalone snapshots keep their existing decoder.
  Bundled SourceFiles obtain UTF-16 length and line count from the build and materialize their
  text on demand. Loading preserves node allocation order, source
  positions, shared properties and type expressions. Files with diagnostics or unsupported
  parser data use the source parser. The build also checks uncommented dependency input,
  recording annotation flags for files without Closure primitives or module syntax. It
  marks top-level property, function, variable and assignment declarations in source order.
  Typed scope creation replays the statement shapes from the snapshot attached to the current
  script. It evaluates declarations, annotations, aliases and initializers against the live
  program in source order. Empty function stubs enter their ordinary scopes and contribute their
  parameter names and writes. Unrecognized shapes, changed scripts and appended statements use
  the ordinary visitor.
  For bare properties annotated with `number`, `string` or `boolean`, the build records the
  native type. The scope builder checks the live annotation and binds it to the current registry.
  Consecutive typed fields on `C.prototype` can share the lookup of that prototype. The
  builder checks the actual scope binding, evaluates each field's live annotation with its
  owner's template parameters, and drops the saved binding at the next ordinary declaration.
  The build records property names in traversal order and identifies statements that cannot
  affect the side-effect, module and extern name-reference checks. Each loaded script keeps
  its original last statement and the arena range of the parse, including detached type nodes.
  Mutations to relevant links, text or annotations invalidate that script’s record. The
  checks walk statements appended after the original prefix and resolve property roots in the
  live scope before skipping extern name diagnostics.
- `jscomp/parallel_parse.rs`: inputs are parsed on up to 8 worker threads into arenas of their
  own (`Ast::new_for_preparse`) while the compiler runs; `CompilerInput#parse` moves a finished
  parse into the compiler's arena (`Ast::append_preparsed`) with the node ids, object sharing
  and error order that parsing in place gives, or parses itself (Java: on the compiler thread).
  Workers read source text when they claim a job. In a pruned graph with file entry points
  and more jobs than workers, they follow static relative imports and re-exports. The compiler
  also queues dependencies found by its module resolver. It checks source text, configuration
  and source kind before it accepts a worker's result.
  No workers start while the machine is busy (on Linux, at least half as many other runnable
  threads as available CPUs, from `/proc/loadavg`): concurrent compiles then parse on their
  compiler threads instead of oversubscribing the CPUs.
- `rhino/rhino_string_pool.rs`: the intern pool is 64 independently locked shards, with a
  per-thread cache for the parser threads (Java: one weak interner). Both look up the same hash
  of the UTF-16 spelling. The shard uses different bits from the bucket and its lookup tag,
  and the tables borrow their keys from the canonical strings. Interned strings are never
  freed, so copying one needs no reference count (`CLOSURE_RS_REFCOUNTED_NAMES` restores
  reference-counted entries, to compare the two).
- `rhino/js_string.rs`: a `JsString` carries its cached `hashCode` beside the reference to its
  code units (Java: a field of the String object), so hashing and comparing unequal strings
  read no code units (`Hash` writes the cached value); two interned strings are equal exactly
  when they are the same entry, and `Ord` short-cuts on identity.
- `rhino/fast_hash.rs`: every `IndexMap`/`IndexSet` uses a multiplicative word hasher instead
  of SipHash (insertion order, so iteration and output, are unaffected).
- `rhino/node.rs`: token and tree links of all nodes live in one dense array (`NodeLinks`) apart
  from the rest of the node; template literal strings are boxed; `get_string_ref`,
  `get_jsdoc_info_ref` read without copying; `removeProp`/`putProp` skip the list rebuild when
  the property is absent.
- `rhino/js_string.rs` `JsStrLike`: `matchesName`, `matchesQualifiedName`, `indexOf`,
  `startsWith`, `endsWith`, `Property.Key#matches` take string literals without allocating.
- `rhino/jscomp_parsing_parser/util/source_position.rs`: positions name their `SourceFile` by a
  copyable `SourceFileId` instead of holding a reference to it.
- `parsing/parser/keywords.rs`: keyword lookup matches bytes (Java: a map); the token type is
  computed without building the keyword string.
- `jscomp/scope.rs`, `var.rs`, `typed_scope.rs`: the fields of scopes and vars that never change
  are mirrored outside the shared arena lock (`ScopeMirror`, `typed_scope_mirror`); `getVar` and
  `declare` of syntactic scopes take the lock once.
- `jscomp/typed_scope_creator.rs`: the never-iterated `reservedNamesForScope` and
  `assignedVarNames` remove entries with `swap_remove`.
- Function type construction reads the ordered JSDoc parameter map in place. Named
  parameters match by name and destructuring parameters by position. Out-of-order
  matches are tracked so unused annotations are reported in declaration order.
- Typed scopes take ownership of their reserved names when the scope builder creates
  them. The type registry reads an existing resolution result after checking the resolver
  phase. It obtains the error reporter when a type still needs resolution.
- A typed scope view records its parent at construction. For an ordinary type name it
  checks declarations and reserved names along the scope chain under one arena read lock.
  Implicit variables still use the usual slot lookup so they can be created on demand.
- `jscomp/typed_scope_creator.rs` retains the input ID for each script and builds a full
  property name when a declaration needs it. A function owner with a declared slot uses
  that slot before constructing the component list for a property-chain lookup.
- `jstype/js_type_registry.rs` resolves dotted type names one property at a time from the
  source string, and searches namespace prefixes only when the registry has Closure namespaces.
- The type registry records which property names have carried visibility, constancy or
  deprecation annotations. Access checks for a name with no such annotation walk the
  implicit prototypes, whose getters can initialize types, and omit the property-table
  probes. A property installed under another name is eligible for all three checks.
- `jstype/js_type.rs` stores large function, enum and proxy payloads behind their registry
  entries. The smaller entries retain the same type handles and allocation order.
  Prototype string-property definitions update the live copy-on-write property table.
- `jstype/property_map.rs` `findClosest`, `object_type.rs` `getOwnSlot`/`getSlot`: the walk reads
  each property map in place instead of copying it.
- `jscomp/compiler_input.rs`: a `CompilerInput` is one `Arc` around its fields.
- `jscomp/rhino_error_reporter.rs` `JSErrorQueue`: the registry error queue's empty check is a
  flag load, not a lock.
- `jscomp/compiler.rs` shares one set of interned extern property names between
  RemoveUnusedCode and OptimizeCalls. Replacing the extern properties starts a new set.
- `jscomp/guarded_callback.rs` stores conditional contexts in the traversal stack and
  links guards to earlier stack entries by index. The polyfill finder borrows property
  names and method candidates until it finds a match. In a normalized tree, a guarded-only
  search skips the name lookup when the expression is unsafe and no resource is guarded.
  RemoveUnusedCode stores a single
  pending continuation or removable inline and queues multiple entries in their original order.
- `jscomp/node_traversal.rs` `get_input`, `syntactic_scope_creator.rs` `ScopeScanner`: the
  CompilerInput found for the current input id is kept (Java keeps the object) instead of being
  looked up by id again; `ImplicitVar::js_name` makes the implicit var names once.
- `rhino/java_lang/charset.rs` `decode`: one output buffer and a fast path for ASCII runs of
  UTF-8 (Java's decoder loop gives the same text).
- `rhino/js_string.rs`: `indexOf` scans for the needle's first unit, then compares the rest;
  `==` with an ASCII `str` compares unit by byte; `""` conversions share one empty string
  (Java's `""` literal is one interned object).
- Type serialization visits borrowed own-property names in UTF-16 sort order. A function's
  synthetic `prototype` entry comes first, including when its property table has the same key.
- The JDK pattern matcher in `rhino/java_lang/regex.rs` keeps capture boundaries and loop
  positions in one register array. Each backtracking alternative saves its input position and
  an index into the log of changed registers. Retrying a branch restores those registers in
  reverse order. The backtracking storage lives for one matching or search operation.
- `jscomp/compiler_options.rs`: the conformance path regex is compiled once per process, not
  per options object (CodePrinter.Builder makes default options per `toSource`).
- `jscomp/scope.rs` `NameArg`, `get_var_of_node`, `typed_scope.rs` `get_var`,
  `abstract_var.rs` `name_equals`: variable names are read by reference instead of copied, and
  `TypedScope#getVar` resolves ordinary bindings and the live owner of a qualified name
  under one arena read. In type inference a flow-slot lookup also returns the declaration
  it used to choose the overlay. Implicit bindings retain their on-demand construction;
  `ImplicitVar::of` checks the name's length first.
- `jscomp/data_flow_analysis.rs` `flow`: the stored lattice element is compared with the new one
  before it is replaced instead of being copied first (Java keeps references); the
  `flowThrough` of MustBeReachingVariableDef, MaybeReachingVariableUse and
  LiveVariablesAnalysis use the owned input instead of copying it; `MustDef`'s map is shared
  copy-on-write.
- `jscomp/process_defines.rs` uses the arena's JSDoc flags to avoid indexing globals when no
  declaration could be a define. It builds an injected namespace at the original point and
  collects valid constant expressions only when it has define declarations to validate. The
  strings recorded by the arena also rule out the `CLOSURE_DEFINES` and misplaced-define
  walks when their markers are absent. A configured zone pattern still checks script names.
- `jscomp/transpilation_namespace.rs`, `compiler.rs`: the native CLI can omit the
  transpiler's global index when every remaining built-in ES2015+ rewrite will skip every
  script. A missing feature set, custom passes, ES5 output or a possible lookup keeps the
  original declaration snapshot. Embedders keep the eager namespace.
- `jscomp/type_inference_pass.rs` records CFG entries as the typed scopes are built and runs
  them in the same traversal order after type resolution, saving a second AST walk. Each entry
  retains its original node and script for diagnostics. With the built-in reverse interpreter,
  straight-line functions run the same entry and statement transfers in control-flow order.
  For an empty extern function declared in a script, variable or assignment, plain named
  parameters take their types directly from the live signature. Entry inference updates each
  parameter node and inferred slot in order. Default and destructured parameters, ES rest
  syntax and nonempty bodies run their usual transfers.
  In the global graph, leading scripts of unconditional declarations and expressions each
  occupy one vertex. Inference visits their statements in order and keeps the separate edge
  that bypasses externs. Debug histograms and custom interpreters use the full graph.
- `jscomp/graph/linked_directed_graph.rs` keeps the first incoming and outgoing edge in each
  node. Additional edges and callers requesting a mutable vector use ordered vectors.
  Control-flow construction resolves both endpoints once when checking for duplicate edges.
- `jscomp/node_traversal.rs`: `getInput` returns the cached input without recomputing its id;
  `getChunk` is read once per script.
- `jscomp/source_file.rs`: the source kind is mirrored in an atomic, so `getKind`/`isExtern`
  take no lock.
- `jscomp/thread_safe_delegating_error_manager.rs`, `compiler.rs` `hasHaltingErrors`: a flag
  set when the manager found no halting errors and cleared by every change to it lets the
  per-node check of CombinedCompilerPass skip the locks.
- `rhino/node.rs` `Ast::prop_masks`: per node, one bit per property type present in its
  property list, in a dense array, so a lookup of an absent property reads neither the node nor
  the list.
- `rhino/node.rs` keeps payloads and property lists separate from source positions.
  Original names use a 32-bit index into an arena table keyed by string identity. The type
  and color array grows only through the last assigned slot, so an untyped parse allocates
  no slots. Worker arenas remap original-name indices when joined.
- Name lookups read the NAME node's string in place instead of copying it
  (`ScopeId::get_var_of_node`; PolyfillUsageFinder, OptimizeCalls, VarCheck,
  RemoveUnusedCode, DataFlowAnalysis#computeEscaped, InlineFunctions, GatherModuleMetadata,
  PeepholeFoldConstants); OptimizeCalls keeps the extern property names as JS strings instead
  of converting each property name to compare it.
- `jscomp/scope.rs` `declare`, `allocate`: a new var or scope takes the arena lock once.
- `jscomp/chunked_vec.rs`: the syntactic scope arena and its mirror grow in fixed-size chunks
  instead of one `Vec`, so growing never copies the scopes and vars already made.
- `jscomp/code_consumer.rs` and `code_generator.rs` borrow punctuation across calls
  and pass single-line tokens directly to the printer. The final printer transfers its
  code and mapping buffers to the output. License tracking uses its exclusive state
  while emitting nodes. ASCII letters and digits use the Java character ranges directly.
- `sourcemap/source_map_consumer_v3.rs` decodes each incoming map into compact or
  wide records, appending fields and carrying the decoded deltas to the next entry.
  The JSON reader scans runs of ordinary UTF-16 units together. Resolving a file
  and column transfers the mapping's owned strings into the result.
- Source maps: `sourcemap/source_map_generator_v3.rs` `JavaAppendable` appends code units
  without making a JS string per write; `util.rs` `escapeString` copies unescaped runs and
  escapes directly; `jscomp/source_map.rs`, `compiler_source_excerpt_provider.rs` reuse the
  file name conversions of the previous mapping and the parsed input map
  (`SourceMapInput::get_cached_source_map`); `cli/java_io.rs` `EncodedWriter` writes UTF-8
  text to a UTF-8 stream without the UTF-16 round trip.
- `sourcemap/source_map_generator_v3.rs` stores file and symbol indices in each mapping and
  assigns their output IDs on first emission. The CLI writes escaped source content and buffered
  VLQ segments directly to its writer. The API that returns a Java string retains its UTF-16
  code units, including lone surrogates.
- `jscomp/reference_collector.rs` `skip_externs_when_unread` (InlineVariables,
  InlineObjectLiterals): a run leaves out the externs (Java traverses them on every run) while
  every NAME in them resolves to a var declared in them, which a traversal of the externs finds
  out and the compiler keeps until a change is recorded inside the externs
  (`ChangeTracker::get_externs_change_count`).
- `jscomp/inline_object_literals.rs` collects references for spellings that can receive an
  object literal, including names generated by splitting another object. It also resolves hoisted
  functions and implicit variables, and fully resolves externs while verifying their summary.
- The reference collector reuses ordered name sites and basic-block boundaries in function
  bodies and plain blocks for inlining, const inference, variable reference checks and
  denormalization. It resolves each name in the current scope. Hoisted functions requiring a
  jump use the ordinary visitor. An arena change, a replaced node payload or an externally
  drained mutation log invalidates saved analyses.
  `CLOSURE_RS_REFERENCE_SITES=off` disables reuse of the ordered sites.
- `jscomp/disambiguate` records property uses in traversal order. When diagnostics do not need
  the full graph, properties used only in externs omit their rename sites and union-find work.
  Extern-only memberships propagate in sparse 64-property words. An edge still schedules
  its destination when any membership is new. Source properties retain their insertion
  and union order, which determines their output names.
- `jscomp/function_argument_injector.rs` collects modified parameters, nested closures and
  uses of the enclosing receiver in one walk for `InlineFunctions`. Modified names retain
  first-use order, and only arrows inherit the receiver of an enclosing function.
- `jscomp/coalesce_variable_names.rs` stores each function's variable interference graph
  in rows of 128 bits. The upstream limit admits fewer than 100 variables. Row membership
  preserves self-edge weights, declaration-order ties and the first visited representative.
  Functions with a single binding or only parameters can skip liveness analysis when the
  coding convention's export queries are pure.
- `jscomp/flow_sensitive_inline_variables.rs` checks for a possible definition and a read
  of the same name outside a loop before constructing a control-flow graph. Hash collisions
  send the function through the full checks. On normalized trees with pure export queries,
  the scan can cover wide bodies. Its recursion depth is bounded. Deep expressions, classes,
  logical assignments to names and nested functions with complex parameters keep the eager
  schedule. The first candidate that passes its local checks triggers backwards analysis
  before any replacement.
  Both analyses share the function's variable map and escape set by transferring ownership.
  The backward analysis stores a single reaching CFG node directly. A second distinct
  node promotes it to a persistent set. At a control-flow join, both the variable map
  and the node sets share branches present on only one path. The inliner can therefore
  test for a single use without enumerating the set. The forward analysis keeps the
  existing definition map when incoming definitions already agree or are already unknown.
- `jscomp/remove_unused_code.rs` scans a script for guarded polyfill references the first
  time the optimizer needs to decide whether a reference in that script keeps a polyfill.
  Each script starts with an empty guard context, and the pass finishes its worklist
  before it changes the AST. This applies to a single run over normalized scripts with
  pure property-test queries. Reusable passes, custom passes and other tree shapes use
  the whole-root traversal. A fresh pass with a pure export predicate reuses a real
  variable's classification within that pass. A sparse index maps its compiler-wide VarId
  to the pass's analysis. Removals still follow first-visit order. Extern and export
  decisions that produce a log entry are evaluated on every use.
- `jscomp/inline_variables.rs` retains an inlining result when another variable may alias it.
  The expert shares the reference list collected at scope exit. Further additions give the
  collector its own copy. A plain parameter or catch binding has no value expression to
  substitute. Its aliases still check assignments and uses of `arguments`.
- Token-based peephole rules declare their candidates alongside the rewrite. The pass calls
  rules in upstream order and checks the current token again after each rewrite. Custom
  rules can run on every token.
- `jscomp/basic_block.rs`: the basic blocks of references are `Rc`, not `Arc`.
- `jscomp/gather_getter_and_setter_properties.rs` gathers accessors by walking the paths to
  current getter, setter and descriptor-call sites in Java traversal order. The arena indexes
  selected tokens on demand, adds new slots on the next scan and records retagged nodes in
  `setToken`. Each refresh checks live strings, parents and function and class shapes, so
  moved, renamed and detached sites retain the behavior of a fresh traversal.
- `jscomp/timeline.rs` keeps change order in the links between events. Deleting a
  function swaps out its index entry in constant expected time.
- `rhino/js_string.rs` `JsStrLike::is_prefix_of`/`is_suffix_of`: `startsWith`/`endsWith` compare
  an ASCII literal with the code units byte by byte instead of converting it first.
- `jscomp/syntactic_scope_cache.rs` (hooks in `syntactic_scope_creator.rs`, `scope.rs`,
  `abstract_scope.rs`, `abstract_var.rs`): a scope made by a `SyntacticScopeCreator` with the
  default redeclaration handler is kept by root node and handed out again by a later pass while
  its code is unchanged and no pass declared or undeclared a name in it (Java scans anew for every
  request); a pass never receives one scope twice. This saves most scans, and much peak memory on
  large bundles. `CLOSURE_RS_SCOPE_CACHE=off` disables it, `=verify` checks every reuse against
  a new scan.
- `rhino/node.rs` `Ast::track_changes`: the arena records every node whose children, token or
  string change (independently of the compiler's change reports, which some passes omit), so
  that the scope cache sees every change.
- `jscomp/scope.rs` records one bit per Java name hash modulo 64 on each scope.
  An ordinary lookup starts at the first enclosing scope whose bits admit the spelling.
  Node and string lookups share a 256-slot table keyed by that scope and the complete
  spelling. Both successful and absent bindings can be reused. Declarations and reparenting
  invalidate entries that could have observed the change. Unrestricted mutable access to a
  scope also sets all its bits. Implicit names consult the current AST and create their
  slots on demand.
- `jscomp/phase_optimizer.rs` uses exact cached subtree sizes for the loop stopping
  heuristic. Each small count fits in two spare bytes in the tree links, preserving the
  20-byte link record. A large subtree has a marker and is counted from its children.
  Changing a child list invalidates the count for that parent and its counted ancestors.
- `jscomp/inline_object_literals.rs` finds candidate names from the arena's object literal
  and function token index. It checks current tokens and ancestry before accepting a name.
  The arena keeps the two most recent token selections so getter/setter gathering and
  object literal inlining can each reuse their index.
- `jscomp/global_namespace.rs` resolves the first component of a qualified name before
  constructing the full spelling. It copies the traversal's chunk handle only for references
  that belong to the namespace. Method-call checks and dead-code removal also read property
  spellings directly from nodes and copy them when adding a retained name to a collection.
- `jscomp/reference_collector.rs` passes the resolved traversal scope into each reference.
  When checking whether an assignment occurs only once in a variable's lifetime,
  `reference_collection.rs` resolves its declaration once across the enclosing basic blocks.
- `jscomp/syntactic_scope_creator.rs` `ScopeScanner::scan_script`: a new global scope takes the
  top-level declarations of each unchanged script (the externs, mostly) from the scope cache and
  makes them again through `declareVar`, instead of walking the script's statements.
- `rhino/node.rs` uses a presence bit to skip absent JSDoc and borrows the first
  `JSDOC_INFO` item from the property list on a hit. Copies, edits and snapshot loads
  need no separate JSDoc map. `rhino/node/snapshot.rs` still consumes the redundant
  profile index for bundle compatibility. `getStaticSourceFile` and `isFromExterns`
  read the `SOURCE_FILE` item by reference.
- `rhino/js_string.rs`: an ASCII `&str` becomes a JS string in one exact-size allocation, the
  empty string (`""`, `Default`) is the string pool's entry (copied without a reference count,
  so parser threads do not contend for it), and `hashCode` is summed four code units per step
  (the same value as Java's loop).
- `rhino/node.rs` `getQualifiedName`: a GETPROP name is assembled in a per-thread buffer and
  copied into its string once; `jstype/equality_checker.rs` `areEqualInternal` copies the template
  type maps only when the left one has keys (`js_type::template_type_map_ref`).
- `jscomp/parallel_parse.rs`: a parse worker keeps one unshared parser configuration for all
  the inputs it parses (instead of one per input).
- `jstype/property_map.rs` `PropertyTable`: the properties are a hash map (Java: `TreeMap`) for
  lookups by name, whose only walks are in key order (`values` sorts, `getOwnPropertyNames`
  returns a sorted set), as Java's.
- `jscomp/var_map.rs` (`AbstractScope#vars`): a scope keeps up to two declared names in itself,
  compared by cached hash, and moves to an insertion-ordered hash map beyond that (Java:
  `LinkedHashMap`), so a lookup through the scope chain reads no hash table for small scopes.
- `jscomp/code_printer.rs` `startSourceMapping`, `compiler_license_tracker.rs`,
  `node_util.rs` `isInSyntheticScript`: the source file name is read in place instead of being
  copied for every printed node.
- `rhino/jsdoc_info.rs` visits type expressions directly in packed property order.
  The extern property collector reads the type roots from the stored expressions.
  Both public collection getters keep their original order and duplicates.
- `jscomp/check_access_controls.rs` reuses the defining property owner for a
  visibility check when both walks start at the same prototype. `type_validator.rs`
  answers the null-or-undefined subtype check directly for known concrete scalars and
  objects. Functions with an unknown native prototype use the general relation.
- `jscomp/infer_js_doc_info.rs` `inferJSDocForProperty`: the qualified name is computed only when
  the JSDoc is attached to the property's type, its only use (Java computes it first).
- `parsing/parser/parser.rs` `peekId`, `getTreeStartLocation`, `parseClassElements`,
  `eatStaticIfNotElementName`, `eatObjectLiteralPropertyName`: the next token's type or start
  position is read in place instead of copying the token (`isClassElementStart` takes the type).
- `rhino/node.rs` `validateProperties`, `serializeProperties`, `getPropListDebugString`,
  `getSortedPropTypes`, `isEquivalentTo`: property lists are walked by reference, without
  reference counting.
- `jscomp/node_traversal.rs`: `AbstractModuleCallback` lends the current module to the callback
  for each node instead of copying it; the default `SyntacticScopeCreator` of a traversal is kept
  in the traversal, not boxed.
- `jscomp/abstract_scope.rs` `isBlockScope`, `isCfgRootScope`, `var.rs` `isImplicitGoogNamespace`:
  the scope root and whether a var is an implicit goog namespace (fixed when the var is made) are
  read from the lock-free mirrors.
- `jscomp/data_flow_analysis.rs` `analyze`, `control_flow_analysis.rs` `prioritizeFromEntryNode`:
  the successors (predecessors) of a node are read from the graph in place instead of being
  copied into a new list; `source_map.rs` `addMapping` reads the node's source file in place.
- `jscomp/compiler_executor.rs` `run_process_on_compiler_thread`, `cli/src/main.rs`: the CLI
  runs on one thread of the compiler's stack size, on which `runInCompilerThread` runs its
  callable in place with the same bookkeeping (Java's executor starts a thread per call, six
  per compile); the thread is parked, not joined, when the exit code is known. One allocator
  heap serves the whole compile instead of one per stage: less memory (6-25% less peak RSS)
  and no heap collection at each thread's exit. If a limit on the address space leaves no room for
  that stack, a smaller one is tried (down to an eighth), and else the first thread compiles.
- `jscomp/source_map.rs` `addMapping`, `source_file_mapping.rs` `get_source_mapping_cached`,
  `compiler_source_excerpt_provider.rs`: the output source map keeps the parsed input map of
  the file it is mapping and the original path it last resolved, so that mapping a printed
  node through the input map takes none of the compiler's locks (Java looks the map up by file
  name for every node).
- `jscomp/reference_collector.rs`: `ReferenceCollector` is generic over its behavior (Java: a
  `Behavior` field), so the per-node `beforeTraverseNode` / `afterVisitNode` hooks that a behavior
  does not override cost no call; `addReference` names the added reference by its index in the
  reference map, so `afterVisitNode` receives it without a second lookup by var.
- `jscomp/serialization/color_pool.rs` reconciles colors using ordered references into the
  input shards. The definitions stay in their original type pools until reconciliation and
  diagnostics finish. A color with one definition stores that reference inline.
  During an in-memory compilation the optimizer receives the already assigned color IDs
  and interned property names. Shards read from TypedAST files reconstruct their IDs from
  the serialized definitions.
- `jscomp/serialization/serialize_types_to_pointers.rs` gathers property spellings and
  assigns type pointers in one postorder traversal. Type summaries are skipped and
  closure-unaware shadows contribute only types. Property filtering begins after the walk.
  Each referenced property records its string-pool offset on its first use in a type.
- `jscomp/invalidating_types.rs` indexes mismatch records by the Java type hash. The builder
  checks type equality within each hash bucket and records distinct pairs of types and source
  locations in insertion order. The finished multimap rebuilds the index from the current types.
  Color serialization hashes the standard native types when it constructs their lookup table.
- Type inference resolves a declared slot directly when a flow scope has no overlays. String
  property tables allocate their shared storage at the first insertion. Template substitution
  shares the original binding map while visiting its values in order and attaches the resolved
  values when the visit finishes. Type equality allocates its cycle table at the existing
  recursion threshold.
- `jscomp/serialization/convert_types_to_colors.rs` transfers the completed type shard to the
  color builder and resolves colors once per observed registry type. Nodes share the resulting
  lookup by TypeId. JSDoc conversion uses the same serialization rules and allocates its
  temporary string index when an annotation actually contains a serialized string.
- `jscomp/serialization/runtime_libraries.rs` indexes the bundled single-shard runtime at build
  time. Each compiler registers its strings, optimization colors and synthetic extern metadata
  during initialization, then decodes source files and scripts on first use. A file keeps its
  identity within the compiler and each script request produces fresh nodes. Packages with path
  aliases, source-map annotations or other shard layouts use the general TypedAST loader.
- `jscomp/polyfill_usage_finder.rs` `Polyfills::from_jar_table`: the jar's polyfill table is parsed
  once per process and shared (Java: the RewritePolyfills, IsolatePolyfills and RemoveUnusedCode
  constructors each load and parse `js/polyfills.txt`).
- `jscomp/node_traversal.rs` `WalkBranch`, `traverse_branch_static`: `traverseBranch` is compiled
  for each callback type and calls `shouldTraverse` and `visit` directly (Java: through the
  Callback interface for every node); the entry points and the handlers of functions, classes,
  scripts, modules and destructuring keep a `dyn Callback` and enter that walk with one virtual
  call.
- `jscomp/pass_gates.rs` (hook in `phase_optimizer.rs` `NamedPass::process`), `rhino/node.rs`
  `PresenceSummary`: a pass whose every effect needs a name, token or JSDoc flag that the arena
  never held (Closure Library idioms, `MSG_` names, CAST nodes, `@export`, ...) is neither created
  nor run (Java runs every pass); the arena keeps a monotone record of the tokens, watched names,
  JSDoc flags and trailing commas it ever held, each gate carries its proof, and VarCheck's `goog.forwardDeclare`
  pattern lives in an arena of its own so that it does not enter every record.
  `CLOSURE_RS_PASS_GATES=off` runs every pass, `=verify` checks every run a gate would skip
  against a fingerprint of the compilation, `=log` names the skipped runs on stderr. An upstream
  sync that changes a gated pass, or what its trigger means, must re-check that pass's gate.
- `jscomp/node_traversal.rs` `TRAVERSAL_TOKEN_CLASS`: `traverseBranch` classifies a node's token
  with one table lookup; tokens without a handler skip the dispatch switch, and `createsBlockScope`
  is asked only for the tokens that can create a block scope (Java: a switch and a call per node).
- `rhino/java_util/bit_set.rs`: `BitSet` stores up to two 64-bit words inline (`Inline([u64; 2])`)
  before spilling to a heap `Vec<u64>`, avoiding heap allocation for dataflow lattices under 128 bits.
- `rhino/node.rs`, `rhino/node/snapshot.rs`: `Ast::append_preparsed` remaps only slots recorded in
  `preparse_node_prop_slots`. When a JSDoc flag has been observed, `Ast::nodes_with_jsdoc_bit`
  scans the property masks. `Ast::changed_flag_nodes` tracks per-node mutations to `JSDOC_INFO`,
  `SIDE_EFFECT_FLAGS`, `IS_CONSTANT_NAME`, and `CONSTANT_VAR_FLAGS` for per-subtree cache
  invalidation.
- `jscomp/syntactic_scope_cache.rs`, `syntactic_scope_creator.rs`: `ScopeContext::of` reuses a
  parent scope's verified `(script, change_root)` tag within the same AST change round, and
  `SyntacticScopeCache` maintains per-subtree `flag_stamps` (`subtree_stamp_with_flags`) alongside
  structural `stamps`.
- `jscomp/pass_gates.rs`, `j2cl_checks_pass.rs`: `PassGate` also gates `rewriteDynamicImport`
  (`Token::DYNAMIC_IMPORT`) and `renameLabels` (`Token::LABEL`), and `J2clChecksPass` skips
  traversing scripts when no J2CL watched name or file marker is present.
- `jscomp/rename_properties.rs`, `rename_vars.rs`: property/variable occurrence accounting uses
  O(N log N) sorting and interned name/slot indices instead of quadratic rescans; `rename_vars`
  walks AST scopes directly with reusable per-scope buffers.
- `jscomp/inline_functions.rs`, `inline_simple_methods.rs`, `inline_object_literals.rs`:
  function-inlining and simple-method passes pre-index candidate names and prune unreachable
  subtrees; `inline_object_literals` pre-filters candidate object-literal sites by enclosing
  top-level function.
- `jscomp/normalize.rs`, `node_util.rs`: normalization avoids redundant child-list allocations and
  reuses direct AST helpers when preparing normalized function and statement shapes.
- `jscomp/remove_unused_code.rs`, `compiler.rs`: `RemoveUnusedCodeCache` (`CLOSURE_RS_RUC_CACHE=off`)
  caches unchanged pure-leaf function analyses with a 128-bit `polyfill_mask` and skips removable
  property tracking when `tracks_removable_properties()` is false.
- `jscomp/parallel_parse.rs`: `parallel_thread_count` scales intra-pass worker threads smoothly by
  `work_items / min_per_thread` (up to `max_threads`, disabled by `CLOSURE_RS_PARALLEL=off` or the
  busy-machine guard).
- `jscomp/code_printer.rs`, `compiler.rs`, `compiler_license_tracker.rs`, `source_map.rs`,
  `sourcemap/util.rs`: large multi-script bundles (`>= 8` non-empty scripts and `>= 500_000` nodes)
  render per-script code and mappings in parallel on up to 4 threads before merging in exact script
  order (`emit_scripts_to_builder`); `sourcemap/util.rs` buffers escaped output in 16 KB
  chunks with ASCII fast-path scanning, and `source_map.rs` caches resolved file/symbol mappings.
- `jscomp/control_flow_analysis.rs`, `control_flow_graph.rs`, `data_flow_analysis.rs`,
  `live_variables_analysis.rs`, `must_be_reaching_variable_def.rs`,
  `maybe_reaching_variable_use.rs`, `dead_assignments_elimination.rs`,
  `coalesce_variable_names.rs`, `flow_sensitive_inline_variables.rs`: read-only CFG construction
  (`compute_cfg_readonly`) and borrowed indexed dataflow analyses (`run_indexed_readonly`,
  `PreparedLiveness`, `PreparedMustDef`, `BorrowedLiveness`, `BorrowedMustDef`,
  `BorrowedReachingUses`) screen large batches of functions in 2048-item parallel chunks on worker
  threads (returning only functions that actually rewrite, or `CompactColoringOutput` for
  coalescing, and dropping graphs/lattices on workers); `FlowInlineCleanCache`
  (`CLOSURE_RS_FSIV_CACHE=off`) skips unchanged leaf functions known to produce zero flow-sensitive
  inlines under the current purity environment and `subtree_stamp_with_flags`.
- `jscomp/process_defines.rs`, `global_namespace.rs`: when no external namespace supplier is given,
  `ProcessDefines` inspects live attached `@define` nodes directly, skips `GlobalNamespace` when no
  live `@define` exists, builds a root-filtered namespace (`GlobalNamespace::new_filtered_roots`)
  pruning off-path containers when defines exist, and skips invalid-location rescans once all live
  `@define` nodes are accounted for. The whole namespace is built when the value of a `@define`
  contains an assignment: `NodeUtil#getBestJSDocInfo` finds the `@define` for the target of that
  assignment as well, so that Java takes it for a define (`/** @define {number} */ var X = a.b =
  y;`; cases `define-value-assigns-*`).
- `jscomp/abstract_peephole_optimization.rs`, `peephole_optimizations_pass.rs`,
  `peephole_substitute_alternate_syntax.rs`, `peephole_fold_constants.rs`,
  `minimize_exit_points.rs`, `statement_fusion.rs`, `exploit_assigns.rs`: all built-in peephole
  rules declare tight `candidate_tokens()` (split by `late` in `PeepholeSubstituteAlternateSyntax`)
  and `FastTokenFilter` predicates (`NameIsUndefined`, `GetPropOnWindow`, `GetPropOnLiteral`), and
  `PeepholeOptimizationsPass` runs a direct post-order `PeepWalker` with lazy feature flushing
  instead of `NodeTraversal`.
- `jscomp/graph/lowest_common_ancestor_finder.rs`, `graph/fixed_point_graph_traversal.rs`,
  `disambiguate/color_graph_node_factory.rs`, `disambiguate/color_find_property_references.rs`,
  `disambiguate/cluster_propagator.rs`, `disambiguate/disambiguate_properties.rs`: LCA coloring
  and fixed-point worksets use dense `Vec` tables indexed by graph node ID; `ColorGraphNodeFactory`
  caches raw `ColorId -> ColorGraphNodeId`; `ColorFindPropertyReferences` walks the AST directly;
  `ClusterPropagator` stores extern memberships in sorted `Vec<(u32, u64)>` and prunes propagation
  to `Ancestors(Reachable(source_prop_nodes))`; `DisambiguateProperties` exits early when no
  non-extern non-invalidated property exists.
- `jscomp/reference_collector.rs`, `reference_collector/function_body.rs`, `inline_variables.rs`,
  `compiler.rs`: `FunctionBodySites` uses 8-byte tagged `Site` entries and records nested empty
  scopes; `replay_body_sites` materializes nested `BasicBlock`s and empty `ScopeId`s lazily;
  `InlineVarsCleanCache` (`CLOSURE_RS_INLINE_VARS_CACHE=off`) skips unchanged simple-parameter leaf
  functions with no local inlines and no outer-name alias dependencies by replaying only pruned
  free-variable `Site`s (`prune_to_slots`), validated via `subtree_stamp_with_flags`;
  `Compiler::set_life_cycle_stage` drops optimization-loop caches when leaving a normalized stage.
- `jscomp/serialization/convert_types_to_colors.rs`, `serialization/serialize_types_to_pointers.rs`,
  `serialization/js_type_reconserializer.rs`, `pure_function_identifier.rs`: type-to-color
  conversion and type-pointer serialization use direct post-order AST walks and dense `Vec` caches
  indexed by `TypeId`; `PureFunctionIdentifier` indexes property summaries by raw property name to
  avoid per-lookup `"." + name` string allocations.
- `jscomp/infer_consts.rs`, `remove_unused_code.rs`, `compiler.rs`, `reference_collector.rs`,
  `reference.rs`, `basic_block.rs`, `syntactic_scope_cache.rs`: `InferConsts` skips unchanged
  already-inferred scripts (`InferConstsCache`) and scans references in a single direct pass;
  `RemoveUnusedCodeCache` extends to `ADVANCED` property-tracking runs via `PropertyAccess` /
  `ReadOnlyPropertyAccess` replay and extern-property-set version guards (`CLOSURE_RS_RUC_CACHE=off`);
  `ReferenceCollector` and `BasicBlock` reuse compact `Reference` / `BasicBlock` layouts and
  zero-copy scope/site lookups.
- `jscomp/inline_object_literals.rs`, `optimize_calls.rs`, `inline_simple_methods.rs`,
  `inline_functions.rs`, `normalize.rs`, `make_declared_names_unique.rs`: `InlineObjectLiterals`
  prunes candidate subtrees via pre-indexed object-literal functions; `OptimizeCalls` and
  `InlineSimpleMethods` use direct recursive AST walks instead of `NodeTraversal` and avoid
  redundant property-name copies; `InlineFunctions` skips unchanged call/declaration rescans and
  reuses per-function analysis scratch; `Normalize` and `MakeDeclaredNamesUnique` avoid per-node
  allocations and redundant name lookups when scopes have no conflicts.
- `jscomp/deps/js_file_line_parser/lines.rs`, `deps/js_file_regex_parser.rs`, `compiler_input.rs`,
  `parallel_parse.rs`, `deps/module_loader.rs`, `deps/module_resolver.rs`,
  `deps/node_module_resolver.rs`, `find_module_dependencies.rs`, `modules/es_module_processor.rs`,
  `es6_rewrite_modules.rs`: `Comments::strip` uses single-pass ASCII/UTF-16 scanning; `CompilerInput`
  prebuilds `DependencyInfo` in parallel on parse workers (`prebuild_dependency_info_parallel`) while
  `ImportQueue` seeds relative ES imports in BFS order; module resolvers avoid redundant path
  normalizations and clones; `FindModuleDependencies`, `EsModuleProcessor`, and `Es6RewriteModules`
  walk module statements directly and cache per-module export/import lookups.
- `jscomp/typed_scope.rs`, `typed_scope_creator.rs`, `flow_scope.rs`, `linked_flow_scope.rs`,
  `type_inference.rs`, `type_inference_pass.rs`, `infer_js_doc_info.rs`,
  `jstype/js_type_registry.rs`, `jstype/property_map.rs`, `jstype/object_type.rs`,
  `jstype/subtype_checker.rs`: `TypedScope` tracks qualified-name root prefixes and `this.`
  presence (`may_have_qualified_name`, `may_have_this_qualified_name`), `JSTypeRegistry` tracks
  qualified type roots and `property_registration_epoch` and indexes property-type maps in place
  without cloning `Vec`s in `register_property_on_type` and `can_property_be_defined`, `PropertyMap`
  walks secondary parents in place via `find_closest_of_type` and exposes `is_own_empty`,
  `ObjectType::get_own_property_keys` builds a `Vec` directly without an intermediate `IndexSet`,
  and `SubtypeChecker` matches covariant native names directly on `JsString`; `TypedScopeCreator`
  fast-paths empty non-synthetic `BLOCK`s and plain function stubs without `NodeTraversal`;
  `TypeInference` caches container-scope globals, checks `is_constructor` before mixin walks, and
  uses zero-allocation `get_property_type` fast paths via `FlowScope::has_qualified_overlay`;
  `InferJSDocInfo` walks the AST directly without `NodeTraversal`.
- `jscomp/type_check.rs`, `type_validator.rs`, `rhino/jsdoc_info.rs`, `rhino/node.rs`,
  `rhino/java_lang/string.rs`, `rhino/jscomp_colors/color_id.rs`, `rhino/jscomp_colors/color.rs`,
  `jscomp/serialization/js_type_color_id_hasher.rs`,
  `serialization/js_type_color_id_hasher_rhino.rs`, `serialization/js_type_reconserializer.rs`,
  `serialization/serialize_types_to_pointers.rs`, `serialization/convert_types_to_colors.rs`,
  `serialization/color_pool.rs`: `TypeValidator` stores `subtyping_mode` in an `AtomicU8`,
  memoizes well-formed templatized types (`expect_well_formed_templatized_type_cached`), fast-paths
  valid property assignments (`can_assign_to_property_fast`), and skips ancestor walks for
  interface properties absent locally; `TypeCheck` fast-paths plain extern function stubs, memoizes
  per-`TypeId` predicates (`type_check_flags`), caches `can_property_be_defined(UNKNOWN_TYPE, ...)`
  (invalidated by `property_registration_epoch`), caches constructor nominal hierarchies, and checks
  `can_assign_to_property_fast` before walking prototype chains for `@implicitCast`; color
  serialization uses a Bloom filter and reusable UTF-8 byte buffer (`write_bytes_utf8`), a 16-slot
  stack fast path in `ColorId::union_from_iter`, `OptimizationTagsKey` JSDoc `Arc` sharing in
  `RemoveTypes`/`RemoveTypesAndApplyColors`, and single-borrow `AstProperties` iteration with
  reusable `ReconcileScratch` sets.
- `rhino/node.rs`, `rhino/node/snapshot.rs`, `rhino/node/snapshot_watch.rs`, `jscomp/compiler.rs`,
  `pass_gates.rs`, `replace_id_generators.rs`, `process_closure_primitives.rs`,
  `cross_chunk_method_motion.rs`, `cross_chunk_code_motion.rs`, `gather_raw_exports.rs`,
  `inline_and_collapse_properties.rs`, `serialization/convert_types_to_colors.rs`,
  `source_map_input.rs`, `cli/java_io.rs`, `cli/abstract_command_line_runner.rs`: pure-boolean AST
  properties and 2-bit `CONSTANT_VAR_FLAGS` are packed into dense per-node `Ast::prop_masks` with
  lazy `change_times` and `side_effect_flags` vectors; `PresenceSummary` records synthetic JSDoc
  bits (`ID_GENERATOR`, `CLOSURE_PRIMITIVE_ID`) and avoids `WatchedName::Goog` poisoning from
  `RewriteJsonToModule`; `PassGate` gates `closureCodeRemoval` and single-chunk/unannotated passes
  exit early without traversing untouched subtrees; `Compiler::clear_js_type_registry` reclaims
  typed-scope arenas early; input source maps pre-decode on a background worker during parsing;
  CLI source-map output streams through a 64 KiB `StreamingFmtWriter`.
- `jscomp/build.rs`, `build/bundled_script_summary.rs`, `source_file/bundled_script.rs`,
  `source_file/declarations.rs`, `typed_scope_creator.rs`, `type_inference_pass.rs`,
  `type_inference.rs`, `default_pass_config.rs`, `reference_collector.rs`, `node_util.rs`,
  `pure_function_identifier.rs`, `check_access_controls.rs`, `make_declared_names_unique.rs`,
  `normalize.rs`: `SnapshotUse::SyntaxAndNonParamNames` separates extern parameter renames from
  structural/name invalidation (`PARAM_NAME`), keeping build-time `BundledScript` metadata
  (`PLAIN_STUB_NO_SCOPE`, `declared_var_names`, `extern_referenced_names`, `normalize_clean`,
  `name_hash_mask`) valid across normalization and later passes; `TypeInferencePass` omits empty
  plain extern stub `TypedScope`s and types their parameters directly; `ReferenceCollector`
  verifies `externs_refer_only_to_externs` on first run via bundled summaries; `NodeUtil`,
  `PureFunctionIdentifier`, `CheckAccessControls`, `Normalize`, and `MakeDeclaredNamesUnique`
  fast-path bundled externs and empty stubs without redundant AST traversals or child scopes.
- `jscomp/parallel_parse.rs`, `compiler.rs`, `dead_property_assignment_elimination.rs`,
  `var_check.rs`, `ast_validator.rs`, `reference_collector/function_body.rs`,
  `flow_sensitive_inline_variables.rs`, `dead_assignments_elimination.rs`,
  `coalesce_variable_names.rs`, `live_variables_analysis.rs`, `must_be_reaching_variable_def.rs`,
  `inline_functions.rs`, `inline_simple_methods.rs`, `optimize_calls.rs`,
  `inline_object_literals.rs`, `inline_variables.rs`, `syntactic_scope_cache.rs`,
  `remove_unused_code.rs`, `scope.rs`, `code_generator.rs`, `sourcemap/base64_vlq.rs`,
  `sourcemap/source_map_generator_v3.rs`, `sourcemap/util.rs`: shared scoped work-stealing helpers (`run_scoped_indexed`,
  `run_scoped_for_each`) parallelize code printing (`emit_scripts_to_builder`, `to_source_array`
  from 40K nodes up to 8 threads), `DeadPropertyAssignmentElimination` (borrowing cached extern
  properties and pre-screening `< 2` `GETPROP` assignments), `VarCheck` validity mode (skipping
  verified bundled extern prefixes and chunking top-level statements), `AstValidator` (read-only
  `ValidatorTarget` across scripts and statement slices when `type_validation_mode == NONE`),
  `FunctionReferenceCache::precompute_parallel`, `InlineFunctions` Walks 1 and 2, and
  single-bundle `OptimizeCalls`/`InlineSimpleMethods` (with bundled-extern skips in
  `InlineSimpleMethods`); dataflow passes use lower parallel thresholds (64) and `O(1)` escaped
  key checks; `RemoveUnusedCode` raises `LeafRecorder` nested-stamp and outer-var limits to 512;
  `ReferenceCollector` skips unchanged or non-candidate top-level functions when no pending
  hoisted global function is referenced (`InlineObjectLiteralsCleanCache` and
  `InlineVarsCleanCache::clean_locals_only_global_fns`, both keyed by
  `SyntacticScopeCache::deep_function_stamp`: the stamps of the function and of every function
  nested in it, each a change scope of its own); `CodeGenerator` and `sourcemap` use
  zero-clone Latin identifiers, ASCII lookup tables (`SAFE_STR_ASCII`, `SAFE_JSON_ASCII`), and
  64 KiB byte-buffered VLQ encoding (`encode_to_bytes`, `MappingNames::emitted_ids`).
- `jscomp/cross_chunk_reference_collector.rs`, `reference_collector.rs`,
  `reference_collector/function_body.rs`, `syntactic_scope_cache.rs`, `guarded_callback.rs`,
  `polyfill_usage_finder.rs`, `remove_unused_code.rs`, `inline_functions.rs`, `optimize_calls.rs`,
  `inline_simple_methods.rs`: `CrossChunkReferenceCollector` takes the references of a function
  body from its cached `FunctionBodySites` (`Behavior::after_replayed_reference` hands each one to
  the behavior that reads `added_reference`); `FunctionReferenceCache::precompute_parallel` looks
  only at the functions `SyntacticScopeCache::take_changed_functions` lists instead of walking the
  tree, and not at all without a second thread; `RemoveUnusedCode` collects guarded polyfill
  usages with `PolyfillUsageFinder::traverse_only_guarded_cached`, which does not traverse again
  a function that is unchanged (its change stamp and those of the functions below it) and that
  `GuardedCallback` reaches with nothing guarded and no conditional linked, so that the usages in
  it depend on its subtree alone (`CLOSURE_RS_RUC_CACHE=off`; `=verify` compares every cached
  collection with a full traversal); the parallel scans of `InlineFunctions`, `OptimizeCalls` and
  `InlineSimpleMethods` split every large non-module script into runs of top-level statements, not
  only a lone one, so that one big file among several chunks is scanned on several threads.
- `jscomp/reference_collector/function_body.rs`, `reference_collector.rs`, `node_traversal.rs`,
  `inline_variables.rs`, `node_iterators.rs`, `compiler.rs`: `FunctionBodySites` also covers a
  body in which nested scopes declare `let`/`const` bindings (`SiteKind::EnterScope`,
  `declares_in_nested_scopes`). In a normalized tree, where every declared name is unique,
  `ReferenceCollector::replay_scoped_body_sites` replays such a body: the traversal enters and
  leaves every nested scope (`NodeTraversal::push_scope_root_quietly`), a name without a binding
  in the body's own scope is resolved at its first site, and the exit of a scope that declares
  bindings is reported to the behavior where the traversal would report it. The other users of
  the sites keep to bodies with one scope. `InlineVariables` records such a function as a clean
  leaf too, unless a nested scope inlined a variable or holds one that depends on a variable
  outside the function (`nested_dirty_fns`). `LocalVarMotion` keeps one `AstAnalyzer` instead of
  asking the compiler for one at every node. `Compiler::add_source_map_source_files` resolves
  the source names of an input source map once (`resolved_source_map_sources`), not again for
  the source map of every chunk.
- `jscomp/build/bundled_script_summary.rs`, `source_file/declarations.rs` (`clean_other`),
  `normalize.rs`: `extern_referenced_names` treats a GETELEM in a global expression
  (`C.prototype[Symbol.iterator] = ...`) as part of it, and the plain parameters and the
  expression name of any function in one as bound in the function's own scope (a body with a
  name still invalidates the summary), so every bundled script has the summary and the first
  InlineVariables run can skip the externs. `normalize_clean` also admits stray `;` statements and
  computed members of qualified names, alone or assigned an empty stub, which both Normalize fast
  paths handle in statement order.
- `jscomp/var_check.rs`, `variable_reference_check.rs`, `reference_collector.rs`,
  `analyze_prototype_properties.rs`, `strict_mode_check.rs`: these passes leave out the original
  statements of unchanged bundled extern scripts and visit only appended ones (Java traverses them).
  VarCheck: in a `normalize_clean` prefix whose `extern_referenced_names` the global scope declares,
  every name resolves and nothing is reported. VariableReferenceCheck
  (`ReferenceCollector::skip_bundled_extern_prefixes`): when every bundled script precedes all other
  non-empty scripts, declares every global name the bundled scripts use, and no other script
  declares such a name (a conservative scan outside functions), a var a bundled script declares is
  checked with its other references, starting as declared (a `var arguments` in an arrow function,
  the only declaration of such a name that scan passes over, redeclares it); a test shows the
  bundled references report nothing on their own with every diagnostic of the pass enabled.
  AnalyzePrototypeProperties marks the `properties` summary of a `normalize_clean` prefix (only
  GETPROPs there; a repeated mark adds an edge that changes nothing). StrictModeCheck has nothing to
  report in a `normalize_clean` prefix (a test checks its shapes).
  `CLOSURE_RS_BUNDLED_EXTERN_SKIPS=off` traverses those prefixes in all four passes.
- `jscomp/scope.rs`, `var.rs`, `compiler.rs` (`scope_arena`, `scope_arena_loan`),
  `implicit_nullability_check.rs`, `typed_scope_creator.rs`: the compiler owns the syntactic
  `ScopeArena` in a plain field and reads and writes it without a lock (it was an
  `Arc<RwLock<..>>` shared with the closure-jstype views). The views (`ScopeView`, `VarView`), which
  the registry calls without the compiler, read the arena only inside `scope::with_static_scope`,
  which lends it to them through the `scope_arena_loan` slot for one registry call and takes it
  back afterwards (also on unwind); the earlier bullets' lock-free `ScopeMirror` keeps only the
  scope fields, the vars are read from the arena.
- `jscomp/js_chunk.rs`: a chunk's final name and the depth and index the chunk graph assigns are
  kept outside the mutex of its inputs and dependencies (atomics for depth and index), so
  `getName`, `isWeak`, `getIndex` and `getDepth` take no lock; `name_ref` reads the name without
  copying it. `var_check.rs` `checkName` compares the current input with the var's input in place
  (`NodeTraversal::get_input_and_compiler`, `VarId::input_ref`) and takes the current chunk from
  the traversal's cache instead of copying both inputs for every name.
- `jscomp/typed_scope.rs`, `typed_var.rs`, `compiler.rs` (`typed_scope_arena`,
  `initialize_type_registry`, `clear_js_type_registry`), `jstype/js_type_registry.rs`
  (`scope_storage`), `jstype/static_typed_scope.rs`: while the compiler has a type registry, the
  `TypedScopeArena` lives in the registry's scope storage (an opaque `Box<dyn Any>` the registry
  only holds), before and after that in a compiler field; the compiler reads and writes it without
  a lock (it was an `Arc<RwLock<..>>` shared with the closure-jstype views). The canonical
  `TypedScopeView` / `TypedVarView` no longer hold a handle to the arena: they read it through the
  registry their lookups receive (`StaticTypedScope::get_slot` and `get_own_slot` take the
  registry, like the slot methods already did), and a scope view keeps its root and its parent's
  view, made with it.
- `rhino/input_id.rs` `InputKey`, `jscomp/reference.rs`, `node_traversal.rs`
  (`get_input_key_of_input`, replacing `get_input_id_of_input`): a `Reference` keeps a copyable
  key of its input id (numbered per distinct id name in a process-wide table, computed once per
  `InputId`) instead of a shared `Arc<InputId>`; two keys are equal exactly when the ids are
  equal, which is all `ReferenceCollection#areInSameFile` asks. The reference stays 24 bytes.
- `jscomp/analyze_prototype_properties.rs` `ChunkIndex`, `cross_chunk_method_motion.rs`: the
  symbol graph's edges and each `NameInfo`'s deepest common chunk name a chunk by its index in the
  chunk graph (`getAllChunks()[index]`), so the fixed-point propagation copies chunks without
  reference counts; `NameInfo::get_deepest_common_chunk_ref` takes the chunk graph and lends the
  chunk. `markReference` computes `getDeepestCommonDependencyInclusive` on the indices.
- `rhino/node.rs` `get_color_ref`: the node's color is lent instead of copied where callers only
  inspect it (`AstAnalyzer#isTypedAsString`, `NodeUtil#mayBeString`, `PeepholeFoldConstants`,
  `PeepholeReplaceKnownMethods`, `ClosureCodeRemoval`, and the color presence checks).
- `jscomp/compiler.rs`, `source_map.rs`, `source_file_mapping.rs`,
  `compiler_source_excerpt_provider.rs`, `sourcemap/source_map_generator.rs`,
  `sourcemap/source_map_generator_v3.rs`, `cli/abstract_command_line_runner.rs`: chunked output
  (`outputChunkBinaryAndSourceMaps`, files, not JSON streams) is computed before its loop by
  `Compiler::prepare_chunk_outputs` when the chunks' scripts have at least 10K nodes
  (`PARALLEL_CHUNK_OUTPUT_MIN_NODES`) and `parallel_thread_count` allows two threads. The scripts
  of all chunks are printed in one batch on worker threads (a `RecordingLicenseTracker` each, as
  `emit_scripts_to_builder` does for the scripts of one chunk) while the compiler thread runs
  `resetAndIntitializeSourceMap` once (after decoding undecoded input source maps, which reports
  nothing); each chunk's code is then assembled in chunk order with the
  `ChunkGraphAwareLicenseTracker`. When no chunk has more than 3/4 of the mappings
  (`PARALLEL_CHUNK_MAPS_MAX_LARGEST_SHARE`; otherwise the loop builds the maps, streaming each to
  its file, as without preparation), each chunk's source map is built on a worker from a copy
  (`SourceMap::try_clone`, `SourceMapGenerator::try_clone`, `SourceFileMapping::try_clone`) of
  that reset map, the state the loop gives the map for every chunk (`reset` leaves the sources
  content, which every chunk adds again unchanged): its mappings are added in order, its wrapper
  prefix set, and `appendTo` writes it into 64 KiB blocks (`BlockText`); the loop writes the
  files in chunk order as before. What waits is kept small: a printed script's mappings are
  packed into varints of the differences from the previous mapping (`PrintedMappings`), a chunk's
  code is held a byte per code unit when every unit fits (`HeldCode`), and a map reserves room
  for its mappings once (`SourceMapGenerator::reserve_mappings`). A panic is resumed where the
  loop would raise it. The maps stay in the loop when an input map does not decode (its lookup
  reports the error) or too few chunks are left. `SourceMappingCache` keeps every file asked
  about and every original file resolved for it (nodes of other files interleave, and a bundle's
  map names many original files in turn), and converts the file name itself instead of going
  through the provider's shared `last_mapping_name`.
- `jscomp/remove_unused_code.rs` `record_function_name_non_local`: a function declaration directly
  in a script marks its name's (outer) var as having a non-local value when it is traversed
  (`isExpressionResultUsed` is true under a SCRIPT). That no longer ends the function's
  `LeafFunctionSummary` recording: the summary notes it (`name_non_local`, with the name as its
  first outer var) and a hit sets the flag right after replaying that var, so the top-level
  functions of a bundle are summarized too. A hit also requires the same
  `isExpressionResultUsed` answer for a named function (`name_value_used`), which depends on
  ancestors outside the function's change scope (`CLOSURE_RS_RUC_CACHE=off` disables all summaries).
- `jscomp/reference_collector.rs` `CollectorCallback::should_traverse`: the input of the current
  script is looked up at every function, not only where a traversal starts at one, so that the
  function shortcuts above (which need a known input) apply from the first function of a script
  on, also in a script none of whose names a behavior with a narrow `needs_name`
  (`InlineObjectLiterals`) has resolved yet. The lookup reads a map and changes nothing else.
- `jscomp/inline_object_literals.rs` `process`, `reference_collector.rs`
  `order_free_global_functions`: the pass first makes a dry run that splits nothing. It splits
  only local variables, each decided by the references inside the function declaring it, so
  while nothing is split the order in which functions are looked at does not matter: the dry run
  jumps to no hoisted global function (it meets them at their declarations), resolves only the
  spellings assigned an object and the names of hoisted functions not declared in a script, and
  skips every global function that is cached clean whatever it references. When it finds nothing
  to split, the pass is done (the pass would make its first split in a function the dry run looks
  at the same way, or knows clean); otherwise the pass runs as before. The dry run changes no
  scope, so the full traversal may receive the kept scopes again
  (`Compiler::start_scope_handout_round`). `CLOSURE_RS_IOL_DRY_RUN=off` disables the dry run,
  `=verify` runs the pass after every dry run and checks that it splits nothing when the dry run
  found nothing.
- `jscomp/inline_variables.rs` `MotionMemo`, `node_iterators.rs`: a failed `canMoveModerately`
  walk (`LocalVarMotion`) from an initialization directly in a script is kept in
  `InlineVarsCleanCache` by initialization and reference NAME nodes, with the
  `subtree_stamp_with_flags` of the statements it depends on (the walk does not enter functions,
  and the stamps cover the side-effect flags of calls). One that stopped at a blocker fails again
  while the initialization's and the blocker's statements are unchanged, the blocker's statement
  still follows and the reference is not in a statement between them (a change between them can
  only stop the walk earlier); any other one while the same statements follow each other
  unchanged. Such walks are long (hundreds of nodes for a global var) and repeated by every run.
  `CLOSURE_RS_IV_MOTION_MEMO=off` disables it, `=verify` walks on every hit and checks that the
  walk fails.
- `jscomp/node_util.rs` `getBooleanValue`, `getNumberValue`, `peephole_replace_known_methods.rs`
  `tryFoldKnownMethods`, `tryFoldKnownStringMethods`: names are compared with the special values
  (`undefined`, `NaN`, `Infinity`; `Array`, `Math`, `Number`) in place instead of being converted
  to a Rust string (or a qualified name built) first, and a method name is converted only for a
  call that can be folded. A lone surrogate matches none of these values either way.
- `jscomp/reference_collector.rs` `replay_body_sites_with_jumps`, `replay_scoped_body_sites`: a
  function body whose cached sites name a hoisted function the collector has not collected yet
  is replayed too (it was collected by the ordinary visitor): at the site where the visitor would
  jump to the function (`maybe_jump_to_hoisted_function`, after adding the reference), the replay
  jumps, with its own state put aside. Such a body declares no function, the jumped-to function
  lies outside it, and for a behavior whose scope exits change only their own scopes
  (`Behavior::scope_exits_change_only_their_scopes`: InlineVariables, InlineObjectLiterals,
  InferConsts, VariableReferenceCheck, Denormalize) what the jump changes lies inside that
  function, so the body's sites stay valid; map entries are made at the first site of each
  spelling, so the jump's entries keep their place. In a bundle most module functions are referenced before their declarations.
  `CLOSURE_RS_REPLAY_JUMPS=off` restores the ordinary visitor for those bodies.
  `try_skip_clean_leaf_function` (`InlineVarsCleanCache`) skips such a clean leaf function too,
  replaying its free sites with the same jumps.
- `jscomp/remove_unused_code.rs` `trailing_parameter_is_empty_pattern`: a function with default
  value, rest or destructuring parameters can have a `LeafFunctionSummary` too (it needed plain
  or unused-marked parameters). A hit skips `removeUnreferencedFunctionArgs`, which changes
  nothing for a function whose parameter vars are all stable (the summary's condition) unless its
  last parameter is an empty destructuring pattern, which it deletes whatever the vars.
- `jscomp/syntactic_scope_cache.rs` `record_changes`, `rhino/node.rs` `Ast::no_changes_since`:
  `record_changes` (run by every scope request and every change stamp read) returns at once when
  the arena recorded no edit since the cache's cursor and no other reader drained the log, which
  is what it would find after draining nothing.
- `jscomp/source_file.rs`, `source_file/line_count.rs`: a source file's lines are counted when the
  count is first asked for, or before its code is cleared (Java keeps the count of cleared code),
  not whenever code is set, so the counts nobody reads (an input source map's, most inputs') are
  never taken; the count is every line terminator less the CRLF pairs (looked for only in a text
  with a CR), in passes the compiler can vectorize, equal to Java's loop.
- `jscomp/source_map_input.rs` `adopt_decoded_from`, `compiler.rs` `add_input_source_map`: an input
  source map that replaces an earlier one of the same input (the file an input's `//#
  sourceMappingURL` names, after `--source_map_input` gave it) takes the earlier map's decoded
  consumer when that decode succeeded and the two texts are equal (Java reads and decodes the map
  twice; decoding depends on the text alone and the consumer is immutable). A decode in progress on
  the background worker is waited for, one not started yet is done first on the compiler thread (as
  the worker does it, reporting nothing) when the compiler decodes both maps anyway; a failed one is
  not shared, so each map still reports its own error. `CLOSURE_RS_SHARED_INPUT_MAPS=off` decodes
  every map. Only if both files can be read again (`SourceFile::can_be_read_again`): what a pipe
  holds is read once, where Java decodes the map.
- `jscomp/type_inference.rs` `declare_module_imports`, `typed_scope.rs` `VarWatch`, `typed_var.rs`,
  `module_import_resolver.rs`: TypeInference declares an ES module's imports at the first node of
  the module body it flows through and again only when something the declaration reads or writes
  has changed since (Java declares them again at every node, each as a new var with the current
  type of the var the import names). The vars read (own vars of their module scopes) and declared
  are watched: the arena's epoch advances when a watched var's type changes, a watched var is
  replaced or removed, declarations are cleared, or a typedef the declaration propagates changes;
  an unchanged epoch means the declaration would make equal vars, differing only in identity and
  index, which nothing reads. Modules with an import resolving to no scope, or to a var outside
  its module scope, declare at every node. `CLOSURE_RS_MODULE_IMPORT_CACHE=off` declares at every
  node, `=verify` declares too and checks each skipped declaration would have made equal vars.
- `jscomp/compiler.rs` `has_halting_errors`, `report_queued_type_registry_errors_to_manager`: the
  check that runs twice per node of every CombinedCompilerPass is inlined down to three flag loads
  (queued registry errors, continue-after-errors, no halting errors); reporting queued errors and
  asking the error manager stay out of line. Taking an empty queue did nothing before either.
- `jscomp/es6_rewrite_modules.rs` `RenameGlobalVars`: the global name of a module-level variable
  is the variable's name, `$$` and the module's global name, computed once per module (Java derives
  the module's name from its path at every reference and splits the result into the terms of a
  qualified name only to join them again); a debug assertion compares it with Java's computation.
- `rhino/java_lang.rs` `string_compare_to` (`String#compareTo`): the UTF-16 units are compared as
  they are encoded, after the common prefix of the UTF-8 encodings, instead of encoding both
  strings into new vectors (the sorting error manager compares diagnostics' source names and
  messages many times each).
- `jscomp/compiler_warnings_guard.rs`, `compose_warnings_guard.rs` (`version`): the composition of
  the J2CL, closure-unaware-code, `@suppress` and options guards that decides each diagnostic's
  level is ordered once and kept while the options guard is unchanged (the contextual guards need
  the compiler, so it was composed again for every diagnostic, their levels computed first); the
  guards are asked in that order until one answers, as Java asks them.
  `CLOSURE_RS_WARNINGS_GUARD_ORDER=off` composes for every diagnostic.
- `rhino/js_string.rs` `java_hash`: the cached `String#hashCode` of a new string is summed sixteen
  units per step (`h·31^16` plus a dot product with constant powers, which vectorizes; the same
  sum mod 2^32), so hashing large texts (input source maps, their `sourcesContent`) costs less.
- `jscomp/source_file/line_count.rs` `line_offsets`, `source_file.rs` `find_line_offsets`: the line
  terminators of each block of sixteen units are found at once (a byte per unit, a test that
  vectorizes) and only the units found are looked at, and a pending line count of the same text
  is taken from the offsets (the two agree, as Java checks).
- `sourcemap/source_map_consumer_v3.rs`, `jscomp/source_map.rs`, `compiler_source_excerpt_provider.rs`:
  the file names and symbol names of a parsed input source map, the resolved original file names
  (`getSourceMapping`'s relative path), the generated file names of `SourceMap#addMapping` and the
  prefix-fixed names of `fixupSourceLocation` are pool strings (`RhinoStringPool::add_or_get`)
  instead of the parsed or converted strings. Each output mapping copies and drops several of them
  (the input-map lookup, the resolved mapping, the generator's file and name keys); a pool string
  needs no reference count for that, so a mapping costs no locked instruction and the workers of
  the parallel mapping resolve share no count. The strings are equal and hash the same.
- `jscomp/compiler_warnings_guard.rs`, `compose_warnings_guard.rs` (`with_guards`): the level of a
  report is what the `ComposeWarningsGuard` of the contextual guards and the options guard would
  return, computed from borrowed guards: the list is built by `addGuard`'s steps (replace the same
  guard, insert before the first guard of the same or a higher priority; the options guard's
  guards last first, its demotion passed on) instead of building the composed guard, which copied
  every guard handle of the options guard per report. `ComposeWarningsGuard#level` evaluates its
  guards under its lock instead of copying the list (the list holds no composed guard).
- `rhino/node.rs` (`NodeType`, `Ast::colors`, `NodeId::set_color_ref`), `jscomp_colors/color.rs`
  (`Color::address`), `jscomp/serialization/convert_types_to_colors.rs`,
  `disambiguate/color_find_property_references.rs`: a node's color is an index into a table of
  the arena (each color object once, keyed by its address and kept alive by the table) instead of
  its own reference-counted `Color` handle. Giving a node a color the caller lends
  (`set_color_ref`, which `RemoveTypesAndApplyColors` uses for every typed node), copying a node's
  type (`copyTypeFrom`, `cloneNode`) and reading it in place (`get_color_ref`, now used by
  `ColorFindPropertyReferences`) cost no reference count. `get_color` still returns a copy, and a
  color reads back as the same object. `append_preparsed` moves a worker arena's colors into the
  table. `rhino::node::JSTypeOrColor` is no longer public (nothing outside `node.rs` used it).
- `rhino/qualified_name.rs` (`QualifiedName::of_units`), `jscomp/module_renaming.rs`:
  `QualifiedName.of` interns each term from its code units (`add_or_get_units`) instead of making
  the substring first, and takes an interned string without a dot as its only term;
  `getGlobalNameOfEsModuleLocalVariable` of an ES or CommonJS module builds
  `name + "$$" + path.toModuleName()` (what the module's global name joins back to) in one buffer.
  Each intermediate string cost a reference-count decrement when dropped.
- `jscomp/code_change_handler.rs`, `change_tracker.rs`, `recent_change.rs`, `forbidden_change.rs`,
  `phase_optimizer.rs`, `performance_tracker.rs`, `validity_check.rs`: `CodeChangeHandler::report_change`
  takes `&self` and the handlers are shared as `Arc<dyn CodeChangeHandler>`, not behind a mutex;
  `RecentChange` and `PhaseOptimizer`'s `ScopedChangeHandler` keep their state in relaxed atomics,
  and `ChangeTracker::increment_change_stamp` is a load and a store (only the tracker writes the
  stamp), so that a reported change costs no locked instruction.
- `rhino/rhino_string_pool.rs`: a thread without a scoped cache (`with_thread_cache`; the compiler
  thread, scoped workers) looks up a direct-mapped table of the `RECENT_SLOTS` (16K) pool entries it
  interned last before taking the lock of a pool shard (two locked instructions per lookup); pool
  entries are never removed, so the table returns what the pool would.
- `parsing/parser/scanner.rs`, `rhino/rhino_string_pool.rs`: the scanner interns the spelling of an
  identifier without escapes straight from the source (`RhinoStringPool::add_or_get_units`, which
  goes through the thread's cache and allocates nothing on a hit) instead of copying it into a
  reference-counted string that `Node.newString` interns later, so the copies the token, the parse
  trees and `IRFactory` make of it cost no reference counts. The parser compares identifier values
  by content only.
- `jstype/union_type.rs`, `js_type.rs`: `UnionType::get_alternates` and `get_union_members` return an
  `Alternates` snapshot (a slice through `Deref`) that copies a union of at most eight members
  instead of cloning the union's `Arc<Vec<TypeId>>`, so that taking and dropping it costs no
  reference count; larger unions share the list. Tests of the list's identity use
  `get_alternates_shared`.
- `rhino/rhino_string_pool.rs`: `LazyInternedStringList` keeps the interned string of each entry in
  a `OnceLock` set by its first `get`, instead of a mutex per entry and a `WriteOnlyBitset` bit, so
  that a `get` of an interned entry is a plain load.
- `jscomp/must_be_reaching_variable_def.rs`, `flow_sensitive_inline_variables.rs`: `MustDef`'s map and
  its `Definition`s are shared with `Rc` instead of `Arc`; `PreparedMustDef`, which the workers of
  `FlowSensitiveInlineVariables` share, keeps the entry definitions as plain values and each run
  builds its entry lattice from them (definitions compare by node, so a fresh copy is equal).
- `jscomp/linked_flow_scope.rs`: lookups of a slot name and of the root of a simple name pass the
  name by reference (`get_var_of_root`), and joins borrow the slot name, instead of copying a
  reference-counted string per lookup.
- `jscomp/typed_scope_creator/typed_externs.rs`, `typed_externs.bin`, `jstype/js_type_registry/snapshot.rs`,
  `rhino/node/typed_snapshot.rs`, `jscomp/build.rs` (fingerprint), `function_type_builder.rs`
  (`ValidatorDescriptor`), `jstype/js_type.rs` (`TypeValidatorFn`): the global scope builder does
  not type the bundled externs when prepared data applies; it decodes the state that typing leaves
  (every registry field it writes, the typed scope arena, the creator's and builder's state, node
  types and `TYPEDEF_TYPE` properties, and the detached parameter lists `inferParameterTypes`
  makes) in its place, relocating nodes per script range and appended block. The data holds, for
  one canonical ADVANCED compile, the encoded state before and after that work and digests of what
  it reads. It applies only when the externs root holds `[synthetic:externs]` and then the
  unchanged parser snapshots of the bundled scripts in canonical order with the expected appended
  statements and node properties (`InferConsts` flags), the encoded state before is the recorded
  one, the coding convention is the default `ClosureCodingConvention`, no synthetic block markers
  are set, no name the bundled externs look up is marked non-nullable or forward declared by the
  program, and every Closure namespace is a legacy one; what `[synthetic:externs]` declares is
  left out of both states and put back by position. The encodings destructure every field, so a
  new field does not compile until it is encoded; the key order of the lookup-only indexes by
  property name is not part of the state. `CLOSURE_RS_TYPED_EXTERNS=off` runs the ordinary path,
  `=verify` runs it and compares the state after it with the data. The data is checked in;
  `CLOSURE_RS_REGENERATE_TYPED_EXTERNS=1 cargo test -p closure-jscomp typed_externs_data_is_current`
  rewrites it after a change to the type system, to typed scope creation or to the bundled externs
  (that test and `typed_externs_verify_on_bundled_externs` fail while it is stale; data made from
  other extern snapshots is ignored).
- `jscomp/typed_scope.rs` `ReservedNames`: a typed scope's reserved names (Java: a
  `LinkedHashSet` that only shrinks after construction) mark a declared name removed instead of
  unlinking it, so declaring each of a module scope's thousands of names no longer moves the rest
  of the set; the live names keep Java's order.
- `jscomp/typed_scope_creator.rs` `FirstOrderFunctionAnalyzer::visit`: the closest container
  scope is looked up only for the returns and assignments that use it (Java: for every node
  outside the global scope); every scope on the traversal's stack already exists, so the lookup
  has no effect.
- `jscomp/control_flow_analysis.rs` `ast_position`: the AST positions are logged during the
  traversal and replayed once, in order, into a table indexed by CFG node, which the priority
  queue's comparator reads (Java: a `LinkedIdentityHashMap` filled for every traversed node and
  read twice per comparison). Only CFG nodes are looked up, after every position is recorded.
- `jscomp/type_inference.rs` `redeclare_simple_var_declared`, `flow_scope.rs` /
  `linked_flow_scope.rs` `infer_simple_slot_type`: a simple name's declaration is looked up once
  per assignment and handed to the flow scope (Java: `updateScopeForAssignment`,
  `redeclareSimpleVar` and `getOverlayScopeForName` each look the same name up in the same
  scope).
- `jscomp/control_flow_analysis.rs` `connect_to_possible_exception_handler`: outside a `try`
  (the innermost exception handler is the function, or there is none) the pure
  `mayThrowException` walk is skipped, since connecting would stop at once.
- `jscomp/control_flow_graph.rs` `new_ast`, `graph/linked_directed_graph.rs` `reserve`: an AST
  control-flow graph starts with room for 16 nodes and 16 edges.
- `rhino/java_lang/message_format.rs` `format_plain`: a message pattern without quotes whose
  format elements are all `{n}` is formatted in place (Java parses the pattern into a
  `MessageFormat` each time `Platform.formatMessage` runs); other patterns are parsed as before,
  and debug builds compare both results.
- `jscomp/type_check.rs` `find_object_with_non_stringifiable_key`: the already-checked types
  keep their `hashCode` and membership compares it before `equals`, as Java's `LinkedHashSet`
  does (the port called `equals` on every element).
- `jscomp/type_inference.rs` `traverse_name`: the outer-scope lookup for an inferred name is
  skipped when the slot found is an overlay slot or a var declared in the container scope or a
  scope nested in it, which the outer var can never equal (unless the name is an implicit one).
- `jscomp/typed_scope_creator.rs` `IdentifyEnumsAndTypedefsAsNonNullable`,
  `jstype/js_type_registry.rs` `may_be_non_nullable_name`: `isNonNullableName` of an
  initializer's qualified name is not asked when no scope root has that name (and no lookup log
  is kept); its lookup scope is found without effect unless the name's root is an implicit var.
- `jscomp/serialization/convert_types_to_colors.rs` `RemoveTypesAndApplyColors`,
  `rhino/node.rs` `color_slot_of` / `set_color_slot`: the node color slot of a type's color is
  found once per type and stored directly on later nodes of that type, instead of being found
  by the color's address for every node. `CLOSURE_RS_COLOR_SLOT_MEMO=off|verify`.
- `jscomp/check_unreachable_code.rs`, `control_flow_graph.rs` `all_valued_nodes_reachable`: when
  every node of a function's graph is reachable after `initScope`, `shouldTraverse` reports
  nothing and skips looking each visited node up among the graph's nodes.
- `jscomp/typed_scope_creator.rs` `IdentifyEnumsAndTypedefsAsNonNullable::replay`: the source
  statements this callback looks at (declarations and expression statements) are recorded with
  their scope by `FirstOrderFunctionAnalyzer`, which walks the same tree with the same scopes just
  before, and visited from that list in the same order; only the externs are walked again.
- `jscomp/check_unreachable_code.rs`, `node_traversal.rs` `CfgObject::FullyReachable`: for a
  root whose graph has every node reachable (`needs_no_graph`, below; it accepts every function
  `ControlFlowAnalysis::linear_function` accepts, whose statements run once, in order),
  `CheckUnreachableCode` neither builds nor walks the graph (`AbstractCfgCallback` still builds it
  if asked for).
- `jscomp/rhino_error_reporter.rs` `map_error`: each thread keeps the diagnostic type it matched
  for each message (bounded); the result depends on the message only.
  `CLOSURE_RS_RHINO_ERROR_MAP_MEMO=off|verify`.
- `jscomp/type_inference.rs` `last_module_root`: `flowThrough` finds the module of a scope
  root once per run of nodes with that root. `CLOSURE_RS_INFERENCE_MODULE_MEMO=off|verify`.
- `jscomp/typed_scope_creator/typed_externs.rs` `after_visit`: the stage test that every node the
  scope builder visits passes is inlined; the work of a watched segment is a separate function.
- `jscomp/check_missing_return.rs`: for a function whose body runs its statements once, in
  order (`ControlFlowAnalysis::linear_function`), the implicit return's only predecessor is the
  last statement (or the body), so `fastAllPathsReturnCheck` of that node decides without the
  graph. Debug builds build the graph and compare; `check_unreachable_code.rs` does the same for
  its fully reachable shortcut.
- `jscomp/function_vars.rs`, `dead_assignments_elimination.rs`, `flow_sensitive_inline_variables.rs`,
  `coalesce_variable_names.rs`, `live_variables_analysis.rs`, `must_be_reaching_variable_def.rs`,
  `parallel_parse.rs`, `compiler.rs`: before they create the scopes of a function, the parallel
  paths of `DeadAssignmentsElimination`, `FlowSensitiveInlineVariables` and
  `CoalesceVariableNames` screen every function on worker threads with the variables
  `FunctionVars::collect` finds from the `Ast` alone: the scopes `get_all_vars_declared_in_function`
  enters, in its order, with what `ScopeScanner` declares in each (same redeclaration tests), and
  the variables a name in a nested function resolves to (`computeEscaped`'s closure capture);
  functions with a CLASS, a synthetic block or a name of an implicit variable below them are left
  to the scopes. The analyses run on stand-in `VarId`s (one per variable of the function, never
  looked up in the compiler; `PreparedLiveness::from_function_vars`,
  `PreparedMustDef::from_function_vars`), exactly as each pass's worker job runs, and a function
  for which the job finds nothing (no dead assignment, no inlining, no merge, or too many
  variables) gets no scopes and no further work; the others go through the existing path (a
  function the coalescing job merges in gets its scopes only to materialize the job's output when
  their variables have the same names in the same order). `CoalesceVariableNames`' traversal then
  does not descend below nodes that are neither in a function with a coloring nor on the path to
  one (`on_path_to_coloring`): nothing there is renamed, and the nodes it visits it visits in the
  same order, so the changes are reported in the same order. DAE and
  FSIV also collect their candidate functions on worker threads, over runs of the statements of
  the scripts concatenated in order (`statement_units`, `collect_in_unit_order`; trees of at least
  50,000 nodes), and DAE reads the phase optimizer's change cutoff once
  (`scope_change_cutoff`) instead of locking it per function. A worker panic only makes the
  function (or the walk) go the serial way (`catch_unwind_quietly`, silent panic hook).
  `CLOSURE_RS_PARALLEL_ANALYSIS=off` turns these sections off; `=verify` screens but gives every
  function the existing path too and checks that its variables, counts and escaped set equal the
  scopes' and that the job finds nothing where the screen found nothing.
- `jscomp/check_unreachable_code.rs`, `node_traversal.rs`: at its first scope `CheckUnreachableCode`
  computes, on worker threads, the graph and the reachability marks of every CFG root below
  (except the roots `settled_without_graph` settles, `needs_no_graph` below, whose graphs it
  knows to report nothing without building them) and keeps the roots whose graph has no unreachable node it would report (a line
  number, no EMPTY or BREAK); `AbstractCfgCallback` enters those as skipped (`set_skip_roots`,
  `is_current_cfg_skipped`), and the check neither computes their graph nor looks nodes up in it
  (at least 64 roots per thread; `CLOSURE_RS_PARALLEL_ANALYSIS=off` turns it off, `=verify`
  computes the skipped graphs and checks that they report nothing).
- `rhino/helper_threads.rs` (`available_cpus`): asks `std::thread::available_parallelism` once per
  process (on Linux each call reads the affinity mask and the cgroup quota files), for all parallel
  sections of the compiler, the source map writer and the runner. It is one if `/proc/self/limits`
  limits the address space or the data size: the stacks of helper threads count there although they
  are hardly used, and the compilation would run out of memory.
- `jscomp/rename_vars.rs`, `rename_properties.rs`, `normalize.rs`, `denormalize.rs`,
  `coalesce_variable_names.rs`, `make_declared_names_unique.rs` (`ContextualRenameInverter`): a
  change scope in which these passes change several nodes is recorded as changed once, so the change
  stamp counts fewer steps than in Java. Its value is seen only as the `change_time` of nodes that
  `--print_tree` and `--print_tree_json` print: with these flags the passes work as in Java
  (`ChangeTracker::set_change_times_are_shown`). So do `peephole_minimize_conditions.rs`, whose cost
  check spares the changes that Java reports for conditions it puts back as they were, and
  `remove_unused_code.rs`, whose summaries report changes in another order. One order is not fixed
  in Java either: the assignments to one unused property are removed in the order of a `HashSet` of
  objects without `hashCode`, which depends on the JVM (`-XX:hashCode=2` gives the order here).
- `cli/abstract_command_line_runner.rs` (`output_name_maps`, `open_together`): the two renaming
  reports are written at the same time, after both files were opened in Java's order, if they are
  two regular files (or new ones); else one after another, as in Java, which writes no property map
  after an error of the variable map.
- `cli/java_file.rs`: names of output files are used as `java.io.File` normalizes them, and their
  directories made as by `File.mkdirs` (not a divergence: Rust's own functions differ). An output
  named `/dev/stdout` after the code went to the standard output is lost, because Java has closed it
  by then. Not reproduced: the frames of the JDK below an error while an output is written (a full
  disk); they depend on how much text Java's buffers held.
- `rhino/helper_threads.rs` (`run_on_threads`, `run_beside`): how parallel sections start their
  helpers. The system may refuse a thread (a limit on tasks or on the address space). The calling
  thread always takes part, takes items from the same source as the helpers and does alone what no
  helper does; no further helper is started after the first refusal. `run_beside` keeps its closure,
  so that the caller can run it if the helper does not start. Places that start threads themselves
  do the same: the prebuild of `compiler_input.rs` does the chunk of a refused thread on the caller,
  the sourcesContent writer of `source_map_generator_v3.rs` escapes the text itself without helpers,
  the parse workers, the background decode of input source maps and `head_start.rs` only prepare
  what the compiler otherwise makes itself. Tests: the
  module's unit tests, `cli/tests/limited_memory_cli_test.rs`.
- `jscomp/syntactic_scope_cache.rs` (`stamp_declaration_change`), `scope.rs` (`set_parent`,
  `set_depth_below_parent`): in a function's change scope, a kept syntactic scope goes stale only
  through a change that a scan of its root can see (the statement lists of blocks and control
  structures, declarations with their binding pattern targets, parameter lists, the names of
  functions and classes, a declared name's string), recorded per scope root on the path from the
  changed node; a stamped function stamps its body, whose scan reads the parameters. A kept scope
  may move to a parent at another depth (a module body rewritten into its script leaves every scope
  below it one level higher) and takes the depth below the parent on every reuse.
  `CLOSURE_RS_SCOPE_DECLARATION_STAMPS=off` restores whole-change-scope stamps and same-depth
  moves; `CLOSURE_RS_SCOPE_CACHE=verify` compares each reused scope, depth included, with a new scan.
- `jscomp/syntactic_scope_creator.rs`, `syntactic_scope_cache.rs`: a scope creator with a
  redeclaration handler of its own (`VarCheck`, `Normalize`'s duplicate declaration handler) takes
  part in the syntactic scope cache: it reuses a kept scope whose scan called no redeclaration
  handler (a new scan of the same code would not call its handler either) and keeps its own scans
  that called none, without replaying script declarations into a global scope. A creator that
  treats provides as redeclarations stays out. `CLOSURE_RS_SCOPE_REDECLARATION_FREE_REUSE=off`
  keeps all such creators out; `CLOSURE_RS_SCOPE_CACHE=verify` also checks the recorded handler
  calls against a new scan.
- `jscomp/denormalize.rs` (`Candidates`), `reference_collector.rs` (the `&mut` behavior forwards
  the function skip hooks): the reference collection that inlines `var` keywords
  resolves only the spellings of `var` declarations without a value in functions (found by the
  pass's first traversal) and of function declarations (so hoisted functions are visited in Java's
  order), skips leaf and top-level functions that hold no such declaration, and passes over the
  variables of a function body whose names it did not resolve: only a declaration without a value
  lets a scope exit change the body. `CLOSURE_RS_DENORMALIZE_CANDIDATES=off` resolves every name;
  `=verify` checks the candidates against a walk of the whole tree.
- `jscomp/check_unreachable_code.rs` (`needs_no_graph`): a CFG root needs no graph when its
  statements show every graph node reachable: statement lists in which only the last statement
  may fail to complete normally (`return`, `throw`, unlabeled jumps; an `if` completes when a
  branch does, a loop always does), no condition with a known boolean value, no `for` without a
  condition or with an increment after a body that cannot complete, and no `do`, `switch`, `try`,
  label, `with` or synthetic block. Such a graph reports nothing (`CfgObject::FullyReachable`).
  `CLOSURE_RS_REACHABLE_SHORTCUT=off` builds every graph; `=verify`, and every debug build, also
  builds the graphs of such roots and checks that none would report (an unreachable node without
  a line, an empty statement or a break, such as the empty increment of a `for` whose body cannot
  complete, is not reported), and `=verify` checks that no straight-line function is left to a
  graph.
- `jscomp/check_unreachable_code.rs` (`all_reachable`), `node_traversal.rs`
  (`AbstractCfgCallback::skip_control_flow_graph`): `CheckUnreachableCode` neither builds nor
  walks the control flow graph of a CFG root whose statements show every graph node reachable:
  statement lists in which only the last statement may fail to complete normally (`return`,
  `throw`, unlabeled jumps; an `if` completes when a branch does, a loop always does), no condition
  with a known boolean value, no `for` without a condition or with an increment after a body that
  cannot complete, and no `do`, `switch`, `try`, label, `with` or synthetic block. Such a graph
  reports nothing. `CLOSURE_RS_REACHABLE_SHORTCUT=off` builds every graph; `=verify` also builds
  the skipped ones and checks that none would report.
- `jscomp/concretize_static_inheritance_for_inlining.rs` (`has_inherits_call`): the pass first
  searches the tree for a `$jscomp.inherits` call and returns without its traversal when there is
  none: the traversal only records classes and static members for `process_inherits`, which acts
  on those calls alone. `CLOSURE_RS_STATIC_INHERITANCE_PRECHECK=off` always traverses.
- `jscomp/closure_code_removal.rs`: the abstract-method and assertion finders, which only read the
  tree and report nothing, run in a plain post-order walk (what they collect comes out in the
  order of the combined `NodeTraversal`, which visits a node after its children in child order).
  `CLOSURE_RS_CLOSURE_CODE_REMOVAL_WALK=off` uses the traversal; `=verify` runs both and compares.
- `jscomp/j2cl_checks_pass.rs`: the equality operators are listed by a plain post-order walk and
  checked after it, in the order the `NodeTraversal` would visit them (the check changes no
  tree). `CLOSURE_RS_J2CL_CHECKS_WALK=off` checks them in the traversal.
- `sourcemap/util.rs` (`write_escaped_string`): runs of characters that need no JSON escape are
  tested and narrowed eight UTF-16 units at a time (`is_safe_json_ascii`, equal to
  `SAFE_JSON_ASCII`) before the per-unit loop.
- `jscomp/optimize_calls.rs` (`UnitReferenceCache`, `collect_with_unit_cache`), `compiler.rs`:
  an `OptimizeCalls` run that ignores the externs takes the references of each unchanged
  top-level unit (a statement of a script, or a whole script) from the previous run and walks only
  the others, then adds them all in unit order (global names filtered then, against the current
  global scope). A unit counts as unchanged while its script argument, the change stamps of the
  unit and of every function in it, and the `is_quoted_string_key` results the walk read are as
  recorded, and the extern-property set is the same object. The cache is cleared with the other
  stamp-keyed caches when the change log is not continuous. `CLOSURE_RS_OPTIMIZE_CALLS_CACHE=off`
  walks every unit; `=verify` walks every unit and compares the cached references.
- `jscomp/remove_unused_code.rs` (`LeafRecorder::outer`, `abort_leaves_inside`,
  `record_outer_var_in_leaves`): a function traversed without a summary no longer ends the
  recordings of the functions around it. Every active recorder sees each event: a var is outer
  to the recorders it lies outside of, a removable added to a var ends only those recorders, a
  hit's summary is absorbed by each, and what marking a var not removable causes is recorded by
  the recorders that hold the var. So a function whose nested function keeps missing (it adds a
  removable to a var of the function around it) gets a summary of its whole subtree. A function
  whose last parameter is an empty pattern ends the recordings around it (a hit skips
  `removeUnreferencedFunctionArgs` for every function in the summary). `CLOSURE_RS_RUC_NESTED=off`
  ends them at every function without a summary.
- `jscomp/remove_unused_code.rs` (`drop_summaries_reading_changed_accessors`),
  `accessor_summary.rs` (`changed_names`): a new accessor summary (DisambiguateProperties renames
  getters and setters) drops only the RemoveUnusedCode summaries of functions whose subtree holds
  a GETPROP, OPTCHAIN_GETPROP or STRING_KEY with a name whose kind changed, the only names a
  function's analysis reads the accessor summary for (`considerForAccessorSideEffects`,
  `AstAnalyzer#getPropertyKind`), instead of every summary. `CLOSURE_RS_RUC_ACCESSOR_KEY=off`
  drops them all.
- `rhino/js_string.rs` (`JsStrLike::equals_units`), `rhino/node.rs` `matches_name`: a NAME is
  compared with a `str` name without converting the name to UTF-16 first (a str of n bytes has at
  most n code units, an ASCII str exactly n). `matchesName` is asked for every variable
  InlineVariables and RemoveUnusedCode look at (`isPropertyRenameFunction`).
- `jscomp/reference_collector/function_body.rs` (`FunctionBodySites::collect_delegating`,
  `SiteKind::Delegate`, `FunctionReferenceCache::delegating_sites`), `reference_collector.rs`
  (`collect_body_from_sites`, `replay_scoped_body_sites`), `node_traversal.rs`
  (`traverse_replayed_child`): a block that holds functions, classes, catch clauses, default values
  or destructuring targets is replayed from sites too (they ended the collection of sites). Each
  such node is a delegate: the replay, with the block's nested scopes entered
  (`push_scope_root_quietly`) and the basic blocks around the node on the block stack, hands it to
  the traversal at its place, so its subtree is traversed (or replayed) as before; map entries are
  made at the first site of each spelling, so the entries a delegate makes keep their place, and a
  function or class declared in a nested scope makes that scope one that declares bindings. These
  sites are kept apart from the others (whose users rely on a body without functions), under the
  block's stamp, which covers the place of each delegate. `CLOSURE_RS_DELEGATING_SITES=off` collects
  such blocks with the ordinary visitor, `=verify` collects the sites again at every use and checks
  that they are the same. A spelling is bound once per body, so a body is traversed instead when a
  name declared in a nested scope has a site outside that scope or is also declared with `var` in it
  (`{ function f() {} var f; }`, which Java accepts; `nested_names_escape`).
- `jscomp/reference_collector/function_body.rs` (`collect_node`): the sites of a destructuring
  ASSIGN (`[x] = rhs`) are collected right side first, the order in which the reference
  collector's traversal, which obeys evaluation order, visits them
  (`NodeTraversal#handleDestructuringOrDefaultValue`); an ASSIGN, although the traversal now has a
  handler for it, does not end the collection of a body.
- `jscomp/remove_unused_code.rs` (`verify_same_summary`, `LeafRecorder::verify_failure`):
  `CLOSURE_RS_RUC_CACHE=verify` also traverses every function a RemoveUnusedCode summary would be
  replayed for and checks that its recording now makes the same summary (outer vars with their
  marks, pinned and required properties, polyfills, nested functions) and passes the checks of a
  kept summary.
- `jscomp/syntactic_scope_cache.rs` (`reuse_global_after_removals`, `global_declarations`),
  `syntactic_scope_creator.rs` (`ScopeScanner::script_declarations_now`, `script_lists`),
  `scope.rs` (`remove_vars_as_rescanned`), `var_map.rs` (`retain`): a kept global scope is
  updated and handed out again when every script that changed since its scan declares a
  subsequence of the name nodes it declared then (Java scans the global scope for every request;
  loop passes mostly change function bodies or remove declarations, while each scan declares
  every extern and program global). The vars of the declarations that are gone are removed and
  the vars after them numbered as a scan would number them, as long as no declaration left has
  the name of one of them (it would make the var) and every declared name node left still has
  its var's name and is in the tree. The declarations made for each script are kept with the
  scope; those of a changed script are found by the scan that records them, without declaring;
  a script with a Closure namespace is scanned anew. Whether a scan would call the redeclaration
  handler (a later declaration of a name finding it declared) is counted again over the
  declarations left when one that is gone called it, so that a creator with a handler of its own
  gets the updated scope only when no handler would be called. `CLOSURE_RS_GLOBAL_SCOPE_UPDATE=off`
  scans anew whenever a script changed; `CLOSURE_RS_SCOPE_CACHE=verify` checks every handed-out
  scope against a new scan (vars, depth and redeclarations).
  a script with a Closure namespace is scanned anew. `CLOSURE_RS_GLOBAL_SCOPE_UPDATE=off` scans
  anew whenever a script changed; `CLOSURE_RS_SCOPE_CACHE=verify` checks every handed-out scope
  against a new scan.
- `jscomp/inline_functions.rs` (`FunctionFactsCache`, `FunctionFacts`), `compiler.rs`: what
  `updateFunctionStateForInlining` computes from a candidate function's subtree and name (the
  size against the limit, direct replacement, non-inlinable parameters, the minimum requirements,
  the uses of the parameters and of `this`, local names) is kept between runs of InlineFunctions,
  each fact computed when the pass first asks for it, while the function's
  `SyntacticScopeCache::deep_function_stamp` (with in-place JSDoc and side-effect flags) is
  current and its name and the size limit are the same (Java computes them on every run).
  `CLOSURE_RS_INLINE_FUNCTION_FACTS=off` computes them on every run, `=verify` computes every kept
  fact again and compares.
- `jscomp/inline_functions.rs` (`KeptSite`, `FindCandidatesReferences::maybe_add_reference_using_mode`):
  a call site that InlineFunctions could not inline a candidate into (the size limit or
  `canInlineReferenceToFunction`) is kept by call node, candidate and mode with the
  `DeepFunctionStamp` of the function around the call (or of its statement of the script) and of
  the candidate, and answers no again while both are current, without making the call's scopes
  (Java checks every call site on every run). Under the same switch as `FunctionFactsCache`:
  `=verify` checks every kept answer.
- `jscomp/remove_unused_code.rs` (`is_guarded_polyfill_use`, `deferred_guard_functions`),
  `polyfill_usage_finder.rs` (`traverse_only_guarded_cached` with `deferred`),
  `guarded_callback.rs` (`GuardedCallbackSubclass::is_function_root`): the guarded polyfill
  traversal of a script, made when a polyfill reference in it is first considered, leaves out
  each isolated function (reached with nothing guarded and no conditional linked, outside every
  function it records) that has no kept usages, and traverses such a function on its own, as a
  root in the context of an isolated function, only when a reference in it is considered (Java
  traverses every script). The guarded usages in an isolated function depend on its subtree
  alone and its traversal leaves no guard behind, so the answer for every node is that of the
  whole traversal; the first run of the pass, with nothing kept, traverses every function of a
  script with a polyfill reference otherwise. `CLOSURE_RS_RUC_GUARD_DEFER=off` traverses them all;
  `CLOSURE_RS_RUC_CACHE=verify` compares every answer with a whole traversal of the script.
- `rhino/js_string.rs` (`JsStrLike::is_prefix_of` for `str`): a name whose first code unit is not
  the ASCII first byte of the prefix is rejected before the prefix is looked at as a whole
  (`isExported` asks every var whether it starts with `$super`).
- `jscomp/remove_unused_code.rs` (`get_var_info`): the mark that a new var info is not removable
  because globals or locals are not removed (SIMPLE) is not seen by the recordings of summaries;
  the var info has no removables, and a summary's hit makes it the same way, while recording the
  mark ended the recording of every function whose first reference to an outer var made its var
  info (`CLOSURE_RS_RUC_CACHE=verify` found such a recording ending where the kept summary did not).
- `jscomp/dead_assignments_elimination.rs`, `flow_sensitive_inline_variables.rs`,
  `coalesce_variable_names.rs` (`process`): without worker threads (one CPU, a busy machine, a
  small input) the three passes screen their functions with `FunctionVars` on the compiler
  thread too, as their parallel paths do on workers (same screen, same order: all functions
  before any work), so the functions the screen rules out get no scopes; coalescing takes its
  precomputing path and the pruned traversal. `CLOSURE_RS_PARALLEL_ANALYSIS=off` restores the
  serial paths of Java's shape; `=verify` takes the parallel paths' verified code with one thread.
- `rhino/js_string.rs` (`PartialEq<str> for JsString`, `JsStrLike::equals_units` for `str`): a JS
  string is compared with a `str` as `equals_units` does, inlined where it is called (nearly always
  with a literal, whose length and ASCII-ness are then known there): a string of as many units as
  the `str` has bytes is equal when every byte is ASCII and equal to its unit; a string with fewer
  units can only equal a non-ASCII `str`, which is encoded to UTF-16; never encoding an ASCII `str`
  (names are compared with `"undefined"`, `"arguments"`, ... everywhere).
- `jscomp/abstract_peephole_optimization.rs` (`has_new_features`, `may_add_features`),
  `peephole_optimizations_pass.rs`: after an `optimizeSubtree` call the pass asks whether the
  optimization added features without copying them into a list, and not for the optimizations
  that declare they never add any (`may_add_features` false: the peephole optimizations of the
  default passes other than PeepholeRemoveDeadCode and OptimizeLetAndConstPeephole;
  `add_feature_to_enclosing_script` checks the declaration).
- `jscomp/inline_simple_methods.rs` (`UnitSignatures`, `InlineSimpleMethodsCache`,
  `process_with_unit_cache`), `compiler.rs`: what the two walks of InlineSimpleMethods find in a
  top-level unit (a statement of a script, or a whole script) is kept between runs: the
  `GatherSignatures` events in walk order (a definition of a function, a name that is not
  inlineable, a renamed property; whether the name is already not inlineable is looked at when
  the events are applied, in unit order, as one walk applies them) and the calls in the order
  `InlineTrivialAccessors` visits them. A unit is walked again when it or a function in it
  changed (`SyntacticScopeCache::cached_subtree_stamp`), when its parent changed or when the
  extern property set is another one; the calls of the units of the sources are then visited in
  unit order, which is the order of the walk (a visit changes the tree only at its call, so the
  later calls are where the walk finds them, and the walk visits no node a visit makes). Java
  walks the whole program twice in every run. `CLOSURE_RS_ISM_CACHE=off` runs the two walks;
  `=verify` walks every unit and compares the events and calls with the kept ones.
- `jscomp/flow_sensitive_inline_variables.rs` (`FlowInlineCleanCache::clean_deep`, `CleanKey`):
  the record of a function FlowSensitiveInlineVariables inlined nothing into (and refused nothing
  for a name of an outer scope) is kept for functions with functions in them too, under their
  `DeepFunctionStamp` (with in-place flags): which of the function's variables the nested
  functions use decides what may be inlined (`computeEscaped`), and everything else the work
  reads lies in the function's own change scope or in the environment the cache already checks;
  a refusal for an outer name is the one input from outside, and such a function is not
  recorded (Java analyses every function again). `CLOSURE_RS_FSIV_CACHE=off` keeps no records;
  `=verify` works on every function a record would skip (without the screen) and checks that it
  inlines nothing.
- `jscomp/unit_cache.rs` (`UnitStamps`, `UnitCache`), `dead_assignments_elimination.rs`
  (`DaeUnitRecord`, `collect_candidates_with_unit_cache`), `compiler.rs`, `lib.rs`: the leaf
  functions with a removable assignment that DeadAssignmentsElimination's candidate walk finds in
  a top-level unit (a statement of a script or module body) are kept between runs, with the change
  stamps of the unit and of every function in it and the unit's parent; the change cutoff is
  applied when they are read. A unit is walked again when one of the stamps advanced (Java walks
  the whole program in every run). `CLOSURE_RS_DAE_UNIT_CACHE=off` walks it all;
  `=verify` walks every unit and compares with the kept list.
- `jscomp/flow_sensitive_inline_variables.rs` (`FsivUnitRecord`,
  `collect_candidates_with_unit_cache`), `compiler.rs`: the candidate functions (with their
  analysis kind and whether they are leaves) that FlowSensitiveInlineVariables' walk finds in a
  top-level unit of a script that is no externs are kept between runs under `UnitStamps`, as for
  DeadAssignmentsElimination. `CLOSURE_RS_FSIV_UNIT_CACHE=off` walks it all; `=verify` walks
  every unit and compares with the kept list.
- `jscomp/inline_functions.rs` (`FunctionFactsCache::candidate_units`,
  `find_candidate_functions_with_unit_cache`): the `FindCandidateFunctions` events of a top-level
  unit (a statement of a script, or a script with a module body), as the parallel walk scans them
  (`scan_candidate_functions_unit`), are kept between runs under `UnitStamps` and whether the
  reach includes globals; every unit's events are replayed in unit order, as the parallel walk
  replays its runs of statements (Java walks the whole program in every run).
  `CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=off` walks it all; `=verify` scans every unit and
  compares the events with the kept ones.
- `jscomp/inline_functions.rs` (`KeptSite::result`, `add_kept_reference`, `supplier_calls`): the
  kept answers of InlineFunctions' call sites include those that can be inlined: the
  `canInlineReferenceToFunction` result is kept under the same stamps, and a current one adds the
  reference (with the scope it is made with) without asking again; most such sites stay
  uninlined over several runs (cost, conflicts). No answer is kept whose computation asked the
  compiler's unique name supplier for a name (a block inlining check of a call with more arguments
  than parameters in a function with inner functions): skipping it would shift every later unique
  name. The pass wraps the supplier it hands the injector to count the names asked for. An
  answer is bound to the root it was computed under (`KeptSite::root`): a call site whose
  function was inlined in place moves, with its node, to another root, where its scope may be the
  global one. No answer is kept whose computation made an expression decomposer
  (`FunctionInjector::decomposer_uses`): the decomposer reads the names of all candidate
  functions and the declarations of the names around the call.
- `jscomp/inline_functions.rs` (`FunctionFactsCache::reference_units`,
  `find_candidate_references_with_unit_cache`, `scan_reference_visits`): what the
  `FindCandidatesReferences` walk may act on in a top-level unit, whatever the candidates (every
  call, every name that is no candidate usage, the functions with a tagged template literal in
  them), is kept in walk order under `UnitStamps`, and the visits of every unit are replayed in
  unit order through the same visit code (Java walks the whole program again in every run).
  Under `CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE`; `=verify` scans every unit and compares.
- `jscomp/remove_unused_code.rs` (`LeafRecorder::outer_var_entry`): a recorder's entry for an
  outer var is found through its index set (the same vars in the same order) instead of a linear
  search of up to `MAX_LEAF_OUTER_VARS` entries whenever a var is marked not removable.
- `jscomp/minimized_condition.rs` (`Slot`): the nodes Java makes while it measures the alternative
  forms of a condition (NOT nodes, the complement of an AND or OR, a comparison with the negated
  operator) are made only when the form they are in is built into the tree, with the source
  information of the same node; the others, never attached in Java either, are not made. Node
  ids are never printed, ordered or compared but for identity, and a built form holds each made
  node once, as in Java.
- `jscomp/node_util.rs` (`try_collect_bundled_extern_variable_names`): the scan of the extern
  scripts that are not unchanged bundled prefixes also takes a function with plain parameters and
  an empty body (adding its name, never a parameter's) and a class (adding its name, scanning its
  members), so a user externs file of such stubs no longer sends `collectExternVariableNames` to a
  `ReferenceCollector` traversal of all externs. `CLOSURE_RS_EXTERN_NAMES=off` leaves both to the
  traversal, `=verify` compares the names with it as sets (their users read them as a set).
- `jscomp/inline_properties.rs` (`ReplaceCandidates::replace_in_traversal_order`): the second
  traversal, which acts only on GETPROPs, is a loop over the GETPROPs the first traversal visited,
  in its order: nothing changes the tree in between, and a replacement changes only the subtree of
  the GETPROP it replaces (visited before it) and is itself not visited.
  `CLOSURE_RS_INLINE_PROPERTIES_DIRECT=off` traverses again, `=verify` traverses and checks that it
  visits the recorded GETPROPs in order.
- `jscomp/rename_labels.rs` (`outermost_labels`, `ProcessLabels::walk`): only the subtrees of the
  labels without a label above them are walked (found among the LABEL token candidates, put in
  the traversal's order, computed keys of class members first), each from an empty namespace, with
  changes reported to the innermost function or script; outside labels the callback does nothing.
  More than 256 outermost labels go to the traversal. `CLOSURE_RS_RENAME_LABELS_DIRECT=off|verify`.
- `jscomp/pure_function_identifier.rs` (`FunctionBodyAnalyzer::update_side_effects_for_node`): the
  default branch asks the pass's own `AstAnalyzer` whether a node type has side effects (Java makes
  a new one per node from the same options and compiler state, which the pass does not change).
- `jscomp/analyze_prototype_properties.rs` (`PrototypePropertiesCache`, `UnitLog`, `RootVar`),
  `cross_chunk_method_motion.rs`, `compiler.rs` (`prototype_properties_cache`): what the traversal
  of each top-level statement does to the analysis is kept between runs as a log of operations
  (name infos by index into a name table shared by the logs; a NAME that resolves to no local var
  and a non-local property root var by name node, looked up in the global scope again; the chunk
  from the script) and replayed while the statement and every function in it keep their change
  stamps, its script and the in-place flags of its keys and class members (quoted, static,
  computed method kinds). A statement starts with the same traversal state in every run (only the
  `[global]` context, the global scope). A local root var is kept by its declaring name node,
  which identifies it within a run as its handle would; an implicit one keeps its handle and the
  statement is not logged. CrossChunkMethodMotion's second run in the chunk motion loop replays
  almost everything. `CLOSURE_RS_PROTOTYPE_PROPERTIES_CACHE=off` traverses every statement,
  `=verify` traverses and compares the log of every statement a replay would have used.
- `jscomp/gather_module_metadata.rs` (`Finder::top_level_only`): without CommonJS processing, a
  NAME `goog` in the arena (every goog call, goog.loadModule and toggle module needs one) or a
  dynamic import, the callbacks act only on scripts and on imports and exports, which sit at the
  top level of a script or of its module body, so only that level is walked (an unchanged bundled
  extern prefix is still left unread first). `CLOSURE_RS_MODULE_METADATA_TOP_LEVEL=off` traverses
  every script, `=verify` traverses and checks that every import and export is at that level.
- `jscomp/inline_properties.rs` (`InlinePropertiesCache`, `GatherLog`), `compiler.rs`
  (`inline_properties_cache`): the gathering traversal of each top-level statement is kept between
  the runs of InlineProperties in the optimization loop as its candidate map updates (a property
  name with a definition that is stored when the name is not in the map yet, or an invalidation;
  whether a definition qualifies depends only on the statement's subtree) and its GETPROPs, and
  replayed at the statement's place while the statement and every function in it keep their
  change stamps with flags (structure and in-place JSDoc) and every color and static-member flag
  the traversal read is the same. Not used while a JSType registry exists (`inConstructor` would
  read JSTypes). `CLOSURE_RS_INLINE_PROPERTIES_CACHE=off` traverses every statement, `=verify`
  traverses and compares the log of every statement a replay would have used.
- `jscomp/es6_rewrite_modules.rs` (`Es6RewriteModules::should_traverse_script`): without a NAME
  `goog` in the arena (goog.declareModuleId needs one) or an `import.meta`, `visit` acts only on
  scripts and on the imports and exports at the top level of a module body, so a module script is
  walked only there, in the traversal's order, with the traversal at the script (its change scope,
  current script and input). `CLOSURE_RS_ES6_MODULES_TOP_LEVEL=off` traverses every module,
  `=verify` traverses and checks that every import and export is at that level.
- `jscomp/analyze_prototype_properties.rs` (`ProcessProperties::prototype_assign_nodes`,
  `get_prototype_property_name_from_r_value`): `visit` pops the non-function prototype assignment
  context its `shouldTraverse` pushed for the node instead of computing the property name again
  (the traversal changes nothing; an early return of Java's `visit` still leaves the context), and
  a GETPROP l-value whose owner is not a GETPROP `prototype` is rejected before its qualified name
  is built (the part before the last dot is the owner's qualified name).
- `jscomp/reference_collector/clean_subtree.rs`, `reference_collector.rs` (frames,
  `try_skip_clean_subtree`, `Behavior::clean_subtree_cache`, `take_scope_exit_report`),
  `inline_variables.rs`, `cross_chunk_reference_collector.rs`, `reference_collector/function_body.rs`:
  ReferenceCollector skips a function whose subtree is unchanged since a run of the same behavior
  found it clean, and adds only the references that its traversal adds to variables declared
  outside it (Java traverses every function on every run). While a function is traversed, a frame
  notes every such free reference with its basic block (also those the filter rejects), the
  names that resolve to nothing and the stamps of the nested functions; a jump to a hoisted
  function hides the frames of the functions that do not contain its declaration. The behavior
  reports what each scope exit did: InlineVariables (in `Mode::ALL`) whether it inlined and the
  depth of the variable an initial value aliases (its only name lookup); a function is clean when
  no scope exit in it inlined or looked up a variable declared outside it. A kept function is
  skipped while its own and nested stamps (with flags), its kind (declaration, expression, arrow)
  and the resolution of its free and absent spellings from the scope around it allow: each free
  reference is added in order, with blocks made from the kept structure below the current block,
  one empty child scope rooted at the function as its scope (InlineVariables and
  CrossChunkCodeMotion read the scope of such a reference only to resolve its name, compare
  closest hoist scopes and ask containment after a same-block check that fails), the filter
  applied, the behavior told (`after_replayed_reference`, `before_traverse_node` and
  `after_visit_node` of the function itself), and a jump made where a reference names a pending
  hoisted function. CrossChunkCodeMotion, whose scope exits do nothing, keeps its own clean
  functions and uses those of InlineVariables recorded without a jump inside (the order without
  jumps is then the same). The clean-leaf replay of InlineVariables now adds the block of the
  function body and leaves out the `let`/`const` names of the body's blocks, so that both record
  the structure a traversal has. `CLOSURE_RS_CLEAN_SUBTREES=off` keeps and skips nothing, `=verify`
  traverses every function a hit would skip and checks that it is clean with the kept free
  references (names, blocks, sites, absent names).
- `jscomp/reference_collector.rs` (`traverse_block_children`, `should_traverse`): while a
  collector makes the summary of the externs (`externs_refer_only_to_externs`), it takes its
  shortcuts (replayed bodies, skipped functions) in the other scripts; the summary reads only NAMEs
  of the externs, which have no cached source input and are traversed as before.
- `jscomp/inline_variables.rs` (`InlineVarsEnvKey::matches`): the caches of InlineVariables are
  kept across a new accessor summary when getters are assumed pure, as `AstAnalyzer` then never
  reads it (GatherGetterAndSetterProperties makes a new one between the first run and the loop).
- `jscomp/variable_reference_check.rs`, `infer_consts.rs` (`InferConstsHandoff`, `HandoffBuilder`),
  `syntactic_scope_cache.rs` (`change_rounds`, `nodes_changed_since`), `compiler.rs`: at each scope
  exit VariableReferenceCheck, which has all references of the scope's variables, evaluates
  InferConsts' filter and `isInferredConst` for every variable declared in the code, and the
  InferConsts run of the checks that follows calls `considerVar` with those answers instead of
  collecting the references of the code again (Java collects them). Both collectors traverse the
  code in the same order, so a local variable has references of the same shape; a global variable
  with a reference from the externs, a global name the externs also declare (a different variable
  in InferConsts' global scope), an answer that would throw and a variable without a name node that
  the filter passes make InferConsts collect as before, and so does any change below the root of
  the code since VariableReferenceCheck ended (changes to the externs, such as VarCheck's
  synthetic declarations, do not count). `CLOSURE_RS_INFER_CONSTS_HANDOFF=off` collects as before;
  `=verify` collects and compares the constant flags of every name in the code.
- `jscomp/strict_mode_check.rs` (`CheckLookahead`, `traverse_leading`), `check_super.rs`,
  `check_side_effects.rs` (`SideEffectEvent`), `check_reg_exp.rs`, `default_pass_config.rs`
  (`CombinedChecksLeadingLookahead`), `compiler.rs`, `syntactic_scope_cache.rs` (`change_mark`,
  `nodes_changed_since`, `ChangeLog`: the changed nodes since a mark, kept while few, else found
  from the stamps): the traversal of checkJsDocAndEs6Modules also runs the callbacks of
  StrictModeCheck (both), CheckSuper, CheckSideEffects and CheckRegExp, keeping what they would
  report (Java: one traversal of the code for each, two for StrictModeCheck); its own callbacks run
  as in the CombinedCompilerPass. Each later pass reports what was kept for it when it runs and
  takes over the result of its traversal while nothing it reads in the code changed since (the
  structure for CheckSuper and CheckRegExp, also JSDoc and flags for the others) and its
  configuration is the same; what reads the externs, which change in between, is done when the
  pass runs (StrictModeCheck's traversal of the externs, CheckSideEffects' collection of them,
  against which it decides the calls it kept). The callbacks see the scopes of their own
  traversals of the code; StrictModeCheck's own callback, which reads scopes made from both roots
  only for `delete name`, keeps nothing after such a DELPROP. Nothing is kept when the traversal
  halts or changes the tree. `CLOSURE_RS_CHECK_LOOKAHEAD=off` traverses as before; `=verify` also
  makes every traversal and compares diagnostics and results.
- `jscomp/inline_functions.rs` (`KeptSite::decomposer_reads`, `decomposer_reads_hold`),
  `function_injector.rs` (`start_logging_decomposer_reads`, `decomposer_for_reads`),
  `expression_decomposer.rs` (`start_logging_side_effected_reads`, `is_side_effected_tree_unsafe`):
  a kept InlineFunctions answer may come from a computation that made an expression decomposer
  (a call inside a larger expression). Such a decomposer reads, outside the call's statement, only
  the known constant functions and the declarations of the names in the trees it asks
  `isExpressionTreeUnsafe(tree, true)` about; each of those answers is logged with its tree, and
  the kept answer holds while the stamps are current and every logged tree gets the same answer
  again in the call's scope (one decomposer per run asks them). An answer whose computation made
  a decomposer without the log is not kept. `CLOSURE_RS_INLINE_DECOMPOSER_READS=off` keeps no such
  answer, `=verify` computes each of them again and compares.
- `jscomp/pure_function_identifier.rs` (`ReferenceKey`, `populate_datastructures_for_analysis_traversal`,
  `AmbiguatedFunctionSummary::name_is_prop`, `FunctionStackEntry::summaries`): the merged reference
  multimap is not built: a variable name never starts with `.`, so Java's keys (names, and property
  names prefixed with `.`) are disjoint and each key's list is that of its own map; the entries
  borrow the lists and are put in Java's HashMap order by the hash code of the prefixed spelling,
  computed without making it (`'.' * 31^length + hashCode`). A property summary keeps its name
  without the prefix (added back for the diagnostic and `toString`). The summaries of the function
  around a visited node are kept on its stack entry, as the map holds them once the traversal
  entered it, instead of being copied out of the map for every node.
- `jscomp/inline_functions.rs` (`prefill_function_facts`), `function_injector.rs`
  (`function_meets_minimum_requirements`), `function_argument_injector.rs`
  (`inspect_function_body`): before the candidate functions are replayed, the minimum
  requirements and the parameter uses (`FunctionFacts`) of the declared candidates without current
  kept facts are computed on worker threads in a few large batches and kept under the same key as
  when the pass computes them; both read only the function's subtree and name and have no effect.
  The parameter uses are prefilled only for functions without default values or destructuring
  among their parameters (the pass never asks `inspectFunction` about the others). Thresholds:
  `node_count() >= 20_000` and `parallel_thread_count(functions, 32, 8)`; without workers nothing
  is prefilled. `CLOSURE_RS_INLINE_FACTS_PREFILL=off` prefills nothing, `=verify` computes each
  prefilled fact again on the compiler thread and compares.
- `jscomp/inline_functions.rs` (`prefill_costs`, `inlining_lowers_cost`), `function_injector.rs`
  (`cost_query`, `CostQuery::lowers_cost`): `inliningLowersCost` runs in two steps, the references
  and chunk graph first, then the part that prints the function to measure it, which reads only
  its subtree; before `trimCandidatesUsingOnCost` the second step is answered on worker threads in
  a few large batches for every function with references, and the retain loop takes an answer
  only for the same query (a second question after block references are dropped is a new query).
  Thresholds: `node_count() >= 20_000` and `parallel_thread_count(functions, 32, 8)`.
  Under `CLOSURE_RS_INLINE_FACTS_PREFILL`: `=off` prefills nothing, `=verify` answers each
  prefilled query again on the compiler thread and compares.
- `rhino/java_lang/hash_map.rs` (`iteration_order`): Java's HashMap order (a stable sort of the
  entries by bucket) is made by a counting sort when the table is at most about four times the
  number of entries, which also counts the bins for the tree-bin check without a map (the
  multimap of PureFunctionIdentifier holds every name and property the program and the externs
  use).
- `jscomp/reference_collector.rs` (`try_verify_bundled_externs_refer_only_to_externs`): the scan
  that makes the summary of the externs without traversing them also takes a function with plain
  parameters and an empty body (the extern stub of a user externs file), whose parameters are vars
  of its own scope and whose declared name is checked like any other global name; such a file sent
  the first InlineVariables run through a traversal of all externs (Java traverses them in every
  run). `CLOSURE_RS_EXTERN_STUBS=off` leaves them to the traversal, `=verify` traverses the externs
  whenever the scan took them and checks that the traversal makes the same summary.
- `jscomp/reference_collector/leaf_screen.rs`, `reference_collector.rs` (`try_skip_clean_subtree`),
  `clean_subtree.rs` (`keep_screened`): a leaf function that InlineVariables (`Mode::ALL`) reaches
  without a kept clean entry, with plain parameters and a body with reference sites, is screened
  from the `Ast`: when every variable declared in its body (or, in a normalized tree, in a block
  of it) is refused by the cheap checks of `StandardVarExpert#analyze` / `#analyzeWithInitialValue`
  and `canInline` (other basic blocks, a property read becoming a call target) before any check
  that may inline it or look up an alias (parameters and a plain function's `arguments` are
  refused at once), its scope exits change nothing and look up nothing, and it is kept with the
  free references its traversal's frame would note (the sites of the spellings no scope of it
  declares that resolve in the scope around it, with the blocks of the function, the body and the
  blocks inside, and the first NAME of each such spelling that resolves to nothing) and skipped
  like a function a traversal found clean (Java traverses it). Another name that may be an
  implicit variable leaves the function to the traversal. `CLOSURE_RS_CLEAN_SEEDS=off` screens
  nothing; under `CLOSURE_RS_CLEAN_SUBTREES=verify` a screened function is traversed and checked
  like every kept one.
- `jscomp/reference_collector.rs` (`try_skip_clean_subtree`, `resolve_kept`), `leaf_screen.rs`
  (`LeafScreen`), `cross_chunk_reference_collector.rs`: a kept clean function whose free
  references no longer resolve as recorded (CrossChunkCodeMotion's scopes leave out the externs, so
  the clean functions it takes from InlineVariables fail at every extern name) is screened before
  it is traversed; for CrossChunkReferenceCollector, whose scope exits do nothing, every leaf with
  reference sites is clean and only its free references are made. Under `CLOSURE_RS_CLEAN_SEEDS`
  and `CLOSURE_RS_CLEAN_SUBTREES` like the other screens.
- `jscomp/reference_collector.rs` (`try_skip_clean_subtree`): a skipped clean function notes its
  absent names in the frames of the functions around it, as its traversal does; the record of a
  function around it then checks them too (before, a function recorded while a nested function was
  skipped did not, and would have been skipped after a declaration of such a name appeared).
- `jscomp/reference_collector/function_body.rs` (`FunctionBodySites::nested_names_escape`),
  `reference_collector.rs` (`collect_body_from_sites`), `inline_variables.rs`, `leaf_screen.rs`: the
  sites of a body in which a spelling declared by a `let` or `const` of a nested scope also occurs
  outside that scope are not replayed (the replay binds a spelling once), nor used to tell declared
  names from free ones. A normalized tree has unique declared names, but an undeclared name keeps
  its spelling (`function f() { use(x); { let x = 1; g(x); } }` lost the inlining of the inner `x`).
- `jstype/js_type_registry/snapshot.rs` (`Writer::bytes_with`, `Reader::new_with`),
  `rhino/rhino_string_pool.rs` (`add_or_get_slice`): the string table of the typed externs data
  writes an ASCII string as its bytes (one number per code unit otherwise) and whether it was a
  string pool entry; the reader interns only those (without first making a temporary string; the
  entry is the one `add_or_get` returns) and keeps the others (qualified names, mostly) plain, as
  the typing it stands for made them.
- `rhino/node/snapshot.rs` (`PackedRows::append`), `rhino/node/snapshot_watch.rs` (`LoadedProps`),
  `rhino/node/typed_snapshot.rs` (`prop_digest_range_since_load`), `jscomp/typed_scope_creator/typed_externs.rs`
  (`Layout::compute_digests`): a bundled script loaded from packed rows keeps the property lists
  (alive) and presence bits it gave its nodes; the digest of the node properties the typed externs
  restore checks feeds, per script range, the loaded source name and only the nodes whose bits or
  list (by address; lists are replaced, never edited) are no longer the loaded ones. Equal
  snapshot bytes give equal loaded properties, so equal digests still mean equal properties; a
  range without a record is digested node by node.
- `rhino/rhino_string_pool.rs` (`LazyInternedStringList`): each string's interned form is set once
  in its own cell (`OnceLock`) instead of a locked slot plus a bitset, so a repeated `get` (the
  runtime library string pool read by the color pool) takes no lock.
- `jscomp/inline_and_collapse_properties.rs` (`AggressiveInlineAliases::alias_references`,
  `KeptAliasReferences`): the references `inlineAliasIfPossible` collects for an alias variable
  (a `ReferenceCollector` over the alias's scope) are kept for the pass run, per variable, with
  the `DeepFunctionStamp` (with in-place flags) of the scope's root, or of the function whose body
  it is, and given again while it is current (Java collects them at every attempt, and
  `inlineAliases` looks at every name again in each iteration that changed something: on `chunks`
  218 attempts in three iterations, 2 inlined). The collection reads only that subtree and the
  alias's own scope object. `CLOSURE_RS_ALIAS_REFS_MEMO=off` collects at every attempt, `=verify`
  collects and compares nodes, inputs, scope roots and basic blocks.
- `jscomp/inline_object_literals.rs` (`InlineObjectLiteralsCleanCache`), `reference_collector.rs`
  (`Behavior::skips_global_class_members`, `in_global_class_scope`): the clean functions
  InlineObjectLiterals keeps and skips include those declared in a class scope of a class at the
  top level (member functions; before, only functions declared in the global scope). What a
  skipped one would add are references to global variables, never split, or to the inner name of
  a class expression, whose declaration (the class's NAME, recorded by the traversal of the class)
  is no declaration an object can be split from. The hoisted functions it is checked against are
  those of the global scope. `CLOSURE_RS_IOL_CLASS_MEMBERS=off` keeps only global-scope functions;
  `=verify` has every function the collector would skip for the pass traversed instead
  (`Behavior::verify_skip`, the same decisions) and panics at a split inside it.
- `jscomp/inline_object_literals.rs` (`process`): InlineObjectLiterals runs its dry run (which
  looks for something to split in any order and saves the pass when it finds nothing) only once a
  function is kept clean: before that, in the first run, it looks at every function the pass looks
  at, and when it finds a split the pass traverses everything again. The dry run changes nothing.
- `jscomp/reference_collector.rs` (`pending_hoisted_deferrable`, `hoisted_name_hits`,
  `Behavior::defers_skippable_hoisted_functions`), `inline_object_literals.rs`: a function the
  behavior lets the collector skip may be skipped although it names a hoisted function the
  traversal has not reached (its traversal would jump there), when that function and every
  pending hoisted function its traversal would jump to in turn are skippable too (at most 64 per
  skip). For InlineObjectLiterals such functions split nothing, and their traversal, wherever it
  happens, acts on no scope exit, so deferring it changes the order of no split (which decides
  the generated names). Top-level statements (below) defer the same way.
  `CLOSURE_RS_IOL_DEFER_HOISTED=off` skips no such function; `=verify` takes the same decisions
  but has every node whose skip deferred a jump traversed as Java does, jumps included
  (`Behavior::verify_skip`, `end_verify_region`), and panics, naming the node, the deferred
  functions and the split, at a split inside it. The decisions do not depend on the other verify
  switches, so this runs with all of them on `verify` (on `chunks`, 1,435 deferred skips are
  checked that way); `CLOSURE_RS_IOL_DEBUG_COUNTS` prints the counts per traversal.
- `jscomp/reference_collector.rs` (`try_skip_top_level_statement`,
  `Behavior::can_skip_top_level_statement`), `inline_object_literals.rs`
  (`CandidateNames::candidate_statements`): InlineObjectLiterals' traversals skip a top-level
  statement of a script (no function, no module body) that holds no candidate object literal
  assignment, unless a name in it refers to a pending hoisted function that may not be deferred
  (as above). A variable the pass splits is declared in a function around such an assignment or,
  outside functions, in a block of the same statement (a script's `let`/`const` is global), so no
  scope exit in another statement splits anything (Java traverses every statement in every run).
  `CLOSURE_RS_IOL_STATEMENTS=off` traverses them all, `=verify` has every statement the collector
  would skip traversed instead and panics at a split inside it.
- `jscomp/remove_unused_code.rs` (`CleanRun`, `try_skip_clean_run`, `verify_contribution`): a run of
  RemoveUnusedCode in the optimizer that follows a run that changed nothing is skipped (Java
  traverses the program again) when every change the tree took since (structural or in the flags a
  run reads, `SyntacticScopeCache::nodes_changed_since`; the compiler's reported changes only make
  it give up early) lies in functions and the innermost function around each change that the
  previous run replayed or recorded a summary for contributes the same: recorded again in the scope
  a run gives it, with the properties pinned at the end of the previous run, its summary passes the
  checks of a kept summary and has the same outer vars and marks, pinned properties, name flags and
  parent. It must contribute that whatever the rest of the run does (`contributes_unconditionally`):
  it requires no pinned property, the functions nested in it included, and each outer var it
  requires not to be removable never is (extern, exported, `arguments`, or not removed with these
  options). Otherwise the run goes ahead, because what is assumed from the end of the previous run
  may support itself: in `this.p = q.p`, `x = [x]` or a method `m` that calls `q.m`, also across
  functions, the only read left can be the one in a removable assignment, which Java then removes. A
  function whose recording ended early is covered only if its kept summary requires no polyfill. The
  end state of a run (marked vars, pinned properties, kept removables) does not depend on the order
  of its steps, with two exceptions. A polyfill reference counts only once the polyfill is
  registered, so functions reached before the last registration are not covered. And `v.p = ...` can
  be removed by itself only if a function or class was assigned to `v` earlier in the run; the
  previous run had Java's order there (`EventOrder`, below), and a function with a summary neither
  assigns a function or class to a var around it nor, if it contributes unconditionally, holds such
  a removable `v.p = ...`. Options, accessor summary and extern properties must be those of the
  previous run; a change at a script's top level, in the externs or in a function without such a
  summary around it, or more than `MAX_CLEAN_SKIP_FUNCTIONS` (64) changed functions, make the run go
  ahead. `CLOSURE_RS_RUC_CLEAN_SKIP=off` runs every time; `=verify` runs a skipped
  run and checks that it changes nothing.
- `jscomp/remove_unused_code.rs` (`EventOrder`, `order_in_doubt`, `traverse_in_order`): the summary
  of a function is replayed when the run reaches the function, or the function is traversed at the
  end if what its summary requires never happened; Java traverses it when its worklist gets there.
  Only one decision of a run depends on that order: an assignment `v.p = ...` reached before a
  function or class is assigned to `v` pins `p`, one reached later can be removed by itself. Each
  run that used summaries therefore notes in which traversals the events of a var lie. If a function
  is assigned to a var after a `v.p = ...` that pinned `p`, or `v.p = ...` is to be removed because
  of a function assigned before, and the traversals do not prove that Java has the same order, the
  run is dropped before it changes the tree, and the pass runs again without summaries. No benchmark
  comes to that. A `RemoveUnusedCode` that is used for several runs (tests only) uses no summaries.
- `jscomp/normalize.rs` (`Normalize::process`): the traversal that propagates constant annotations
  (with the duplicate declaration handler) starts a new scope handout round, so it may receive the
  scopes the traversal of `NormalizeStatements` just received and left unchanged (with the
  `SyntacticScopeCache`'s usual tests, and only scopes whose scan called no redeclaration handler);
  nothing of the first traversal is read during the second. `CLOSURE_RS_NORMALIZE_SCOPE_ROUND=off`
  scans them anew; `CLOSURE_RS_SCOPE_CACHE=verify` checks each reused scope.
- `jscomp/syntactic_scope_cache.rs` (`reuse_global_merged`), `scope.rs` (`RescannedVar`,
  `rebuild_vars_as_rescanned`), `var_map.rs`: a kept global scope rooted at a ROOT node whose
  scripts changed is updated to what a scan makes now instead of being scanned anew: the
  declarations of each unchanged script are the kept ones, those of a changed script are found by
  a scan of its top level that only records them; going through them in script order (reading
  each name now), a var of the scope that no earlier declaration took and that has the same node
  and input is kept (renumbered), any other first declaration makes a new var, later ones count
  as redeclarations, and the vars nobody took are dropped. A Closure namespace anywhere leaves the
  scope to a new scan. `CLOSURE_RS_GLOBAL_SCOPE_MERGE=off` restores the removal-only update and
  new scans; `CLOSURE_RS_SCOPE_CACHE=verify` checks every updated scope against a new scan.
- `jscomp/peephole_optimizations_pass.rs` (`PeepholeFixpoint`, `FixpointRun`), the
  `fixpoint_context_tokens` / `script_features_read` audits of every peephole optimization,
  `rhino/node.rs` (`Ast::track_data_changes`), `syntactic_scope_cache.rs` (`change_clock`,
  `unchanged_since`): a traversal of a peephole pass records each statement (a child of a BLOCK,
  SCRIPT or MODULE_BODY) whose visit, of the statement and of every node below it, changed nothing
  (no change report, no error, no feature), and a later traversal with the same optimizations
  skips it while nothing in it changed (Java visits every node of every changed function in each
  round of the pass's loop and in each run). The audits say which tokens' visits may read beyond
  their statement (RETURN and THROW: the node after them in control flow; LABEL and SWITCH:
  MinimizeExitPoints asks whether they lie in a loop; LET and CONST: OptimizeLetAndConstPeephole
  asks about the block around them); a statement with such a node or a nested function (another
  change scope, which subtree comparisons, cost estimates and CollectPropertyAssignments read)
  below it is not recorded, one that is such a node itself is skipped below and visited itself.
  `Ast::track_data_changes` makes every in-place change of node data a visit reads (properties,
  colors, numbers) a flag change, so the statement's stamps cover it; the options, the life cycle
  stage, the accessor summary (when getters are not assumed pure), `has_reg_exp_global_references`
  and the stamp resets key each traversal, and the script features CollectPropertyAssignments
  reads key each record. A record made on the normalized AST also holds for the same pass on the
  denormalized one (each optimization only does less there) unless its visit took the one path
  ReplaceKnownMethods takes only when normalized (`peephole_normalized_reads`).
  `peephole_remove_dead_code.rs` (`StatementSideEffects`): the side-effect answer for each
  statement of a block in `try_optimize_block` is kept in the same way.
  `CLOSURE_RS_PEEPHOLE_FIXPOINT=off` keeps nothing; `=verify` traverses every skipped statement as
  well and panics if that changes anything (for one visited itself: if anything below it does; if
  only the stamps moved, the tree itself is compared, because PeepholeFoldConstants takes a value out
  of an object literal and puts it back to look at the rest),
  and computes every kept side-effect answer again; `CLOSURE_RS_PEEPHOLE_FIXPOINT_STATS=1` prints
  the statements checked, skipped and recorded per traversal.
- `sourcemap/gson/stream/json_reader.rs` (`next_quoted_value`, `seek`): Gson reads a quoted value
  from its 1024-unit buffer, refilled from the input as it goes, into a growing StringBuilder once
  the value has an escape or runs past the buffer. Here the value is read from the input itself
  (the buffer holds a copy of it): a value without escapes is copied once, a value with escapes is
  assembled in a buffer the reader keeps, and the plain runs are found a few units at a time, then
  sixteen at once. The buffer is refilled from the end of the value if the value ran past it.
  Where the buffer starts is not observable (line and column are relative to it, and the
  byte-order-mark test of `fillBuffer` cannot hold inside a value); each error is raised at the
  unit, and with the position, Gson raises it at. A test compares both loops on random documents.
- `sourcemap/source_map_consumer_v3.rs` (`MappingBuilder::build_entries`, `get_entry_for_line`,
  `MappingEntry`), `base64_vlq.rs` (`decode_units`): an input map's mappings are decoded from a
  slice of its units (Java: a `StringCharIterator`, with the same exception past the end); the
  output map's lookups (`compiler_source_excerpt_provider.rs`, `get_source_mapping_cached`) read
  the fields of the entry `getMappingForLine` would build its mapping from and build the resolved
  mapping once, and keep the path resolved for each source of an input map by the source's index.
- `jscomp/compiler_source_excerpt_provider.rs` (`get_relative_path`, `relative_paths`),
  `source_map_resolver.rs` (`relative_path_string`, `source_file_at`): the path
  `SourceMapResolver#getRelativePath` resolves for an input map's path and a source it names is
  resolved once and used for both the names of the map's sources (`addSourceMapSourceFiles`) and
  the original source a mapping into it registers. `CLOSURE_RS_SOURCE_PATH_CACHE=off` resolves
  every path anew; `=verify` resolves each kept path anew as well and panics if it differs.
- `jscomp/compiler.rs` (`resolve_sibling`): `String#split("/")` on the Rust strings, as slices
  (Java's split of a one-character literal); a test compares it with the split of the port.
- `sourcemap/util.rs` (`write_escaped_string`): every escape is written as a fixed six-byte copy
  of which the escape's own bytes are kept.
- `jscomp/print_stream_error_report_generator.rs` (`ReportText`), `cli/command_line_runner.rs`
  (`drain_compiler_error_stream`): a report's text is written to the generator's stream in one
  piece when the report ends (or when formatting a message panics), and what the compiler wrote
  to its error stream goes to stderr in one write at each drain (Java prints each message and its
  line end as it goes: two system calls per message on an unbuffered stderr). The same bytes reach
  stderr in the same order at the same points; nothing else is written in between.
- `rhino/java_lang/charset.rs` (`Charset::decode`): a run of ASCII bytes of UTF-8 is measured
  sixteen bytes at a time (their high bits tested together) and widened in one copy (Java's
  decoder converts one byte at a time); a test compares it with the byte-at-a-time decoder.
- `jscomp/source_file/line_count.rs` (`num_lines`): the line terminators and the CRs of each block
  of 64 units are counted in bytes, without a branch (the same count as the filter it replaces,
  which the compiler did not vectorize; every input is counted when its parsed code is cleared).
- Capacities sized before tables fill (no decision depends on them, so no switch): a `Vec` or
  map that grows by doubling copies itself each time and holds the old and the new block at
  once; reserved room that is never written is address space only. `rhino/node.rs`
  (`Ast::reserve_nodes`, `estimated_parse_nodes`, `grow_node_column`) and
  `jscomp/compiler.rs` (`reserve_node_arena`, `estimated_program_nodes`): before parsing, the node
  arena's columns get room for the inputs' nodes (a bundled extern's count from its snapshot,
  `bundled_extern_node_counts.rs` made by `build.rs`; other files one node per six code units of
  their length or file size) and a quarter more for the passes; a preparse arena of a large file
  gets its file's estimate and a fifth more (`parallel_parse.rs`, `MIN_RESERVED_PREPARSE_NODES`:
  room reserved and not used in hundreds of small arenas is resident with the allocator's default
  settings); the lazily grown per-node columns (types,
  change times, side-effect flags, the scope cache's stamps and roots) take the arena's room at
  their first growth. `typed_scope_creator/typed_externs.rs` (`ProgramRest`) and
  `jstype/js_type_registry/snapshot.rs`: the typed externs restore reserves types, properties,
  typed scopes and vars for the program outside the externs. Sizes of the last run, an eighth
  more: `RemoveUnusedCode` arenas (`RunSizes`; the first run from the program's size), the
  `AnalyzePrototypeProperties` tables and graph (`AnalysisSizes`), `InlineVariables` experts per
  mode, the CFG of each root (`control_flow_analysis.rs`, `LastGraphSizes`, shared by all threads),
  an `OptimizeCalls` unit recording and each reference list (the previous run's map is kept),
  an `InlineFunctions` unit scan. Sizes known when a table is made: per-scope `InlineVariables`
  tables, `FunctionVars`, the `PureFunctionIdentifier` summaries (from the reference map), the
  `CrossChunkCodeMotion` symbols (declaration statements), the disambiguation and
  `InlineProperties` name tables (extern property names), a script's printer buffers (from its node
  count, `code_printer.rs`). An empty table too small is made anew instead of grown (growing
  copies the old block). Strings: ASCII sources are decoded straight into the string's array
  (`JsString::from_latin1`, `charset.rs`), `JsString::concat` fills an array of the exact size, and
  built code is copied once (`CodeBuilder::to_js_string`, `MappedCodePrinter::get_code`,
  `StringBuilder::to_js_string`); `FunctionBodySites` collects sites in a kept thread-local buffer.
- `rhino/js_string.rs` (`JsString`, `LONG`, `long_hash_code`): a string of 512 code units or more
  (a file's text, a source map and its strings, printed code) carries a key made from its length
  and sixteen units instead of its `hashCode()`; the key is a function of the code units, so equal
  strings still have equal keys, which is all equality and hashing use. `hashCode` of such a
  string is computed when first asked and kept by contents in one locked table (Java caches it in
  the string when first asked); short strings are unchanged.
- `sourcemap/source_map_generator_v3.rs` (`add_sources_content_read_later`, `SourceContent`),
  `jscomp/compiler.rs` (`add_files_to_source_map`): with `--source_map_include_content` an input's
  code is read (`getCode`, the same code Java reads when the map is reset) when a map that names the
  input is written, instead of for every input at every reset: an input whose nodes all map through
  its input source map is not decoded again, nor kept. This holds only if the text cannot be
  different by then (`Compiler::set_sources_stay_unchanged`, `cli/unchanged_sources.rs`): the runner
  knows all sources and all outputs beforehand (a map path is given; no `--chunk=auto`, debug log
  directory, restored stage or TypedAST list), every source is in memory or a regular file
  (`SourceFile::can_be_read_again`), no output, standard output and error included, is the same file
  as a source, and the code goes into no pipe, whose reader may replace a source. Files are compared
  by device and inode, elsewhere by length and times; an output that does not exist yet and has `..`
  in its path counts as doubt. Otherwise the code is read where Java reads it, at the start and at
  every reset of the map, and `prepare_chunk_outputs` is not used, because Java resets the map after
  it opened the files of the first chunk, one of which may be a source. Without chunks Java ends the
  run in `Compiler.init` if it cannot read a source ("Cannot read code of a source map's source
  file."): when the code is read later, the runner looks for such a source once the compilation has
  errors, before it reports them (`Compiler::source_map_read_error`). With chunks the parser reports
  the file, as in Java.
- `jscomp/source_map_input.rs` (`decode_raw`, `adopt_decoded_from`), `jscomp/source_file.rs`
  (`has_code_of_by_bytes`): an input source map's text is read without keeping it in its source file
  (Java keeps it until the end) and dropped once parsed; a map that replaces another of the same
  input is compared with it by the files' bytes when both are files on disk in the same charset
  (equal bytes decode to equal text), else by the texts, read again without keeping them. Only an
  inline map's text is asked for again (`getBase64SourceMapContents`), and it is in memory. Only if
  both files can be read again (`SourceFile::can_be_read_again`): what a pipe holds is read once,
  where Java decodes the map.
- `rhino/java_lang/charset.rs` (`ascii_string`, used by `utf8_encoded_text` and
  `JsString::to_string_lossy`): a string of ASCII units becomes a Rust string by narrowing every
  unit to its byte in a string of the exact size (tests and copy that vectorize); other strings
  are decoded char by char as before (the result is the same for ASCII).
- `rhino/java_lang.rs` (`character_flags`, `ASCII_FLAGS`): the `Character` properties of an ASCII
  character (`isWhitespace`, `isJavaIdentifierPart`, ... ; identifier checks, excerpt padding) are
  read from a table built from the ranges at compile time instead of a binary search of the
  ranges; a test compares the table with the search.
- Reference counts not taken (atomic increments and decrements of `Arc`s and of the change stamp;
  no decision, so no switch). `parsing/parser/scanner.rs`: an identifier without escapes is
  interned when it is scanned (`RhinoStringPool::add_or_get_slice`), so its token, the parser and
  the IR factory share the pool entry the factory's `addOrGet` would return, without a temporary
  string per identifier. `jscomp/change_tracker.rs` (`increment_change_stamp`): only the tracker
  writes the stamp, so a load and a store replace the locked add. `rhino/hamt_pmap.rs`: children
  are borrowed while two maps are reconciled or compared (`get_child`, `equivalent`), and a new
  child array is collected in one allocation from the children it keeps (`insert_child`,
  `replace_child`, `delete_child`) instead of copying all of them and then changing the copy.
  `jscomp/linked_flow_scope.rs`: the overlay scope of a lookup or inference is borrowed from the
  flow scope's map, and names are passed to scope lookups by reference (a root without a dot
  included). Getters that only read: `NodeUtil::get_source_file_ref` (a scope builder checks
  for a source file), `NodeId::srcref_if_missing` and `set_static_source_file_from` (the
  property list is walked by reference), `template_type_map_ref` in `getTypeParameters` and a
  prototype's construction check, `AmbiguateProperties::get_color`, a GlobalNamespace name's
  base name, the chunk passed to `maybeHandlePrototypePrefix`.
- `rhino/fast_hash.rs`, `Cargo.toml`, `rhino/Cargo.toml`, `rhino/node.rs`, `jscomp/remove_unused_code.rs`,
  `jscomp/make_declared_names_unique.rs`, `jscomp/reference_collector/function_body.rs`,
  `jscomp/syntactic_scope_cache.rs`: `LookupMap`/`LookupSet` wrap `hashbrown` with `FastBuildHasher`
  and `inline-more`, exposing no iteration API so lookup-only tables avoid `IndexMap`'s second
  indirection while keeping deterministic output. `FunctionBodySites::collect_sites` reuses a
  per-thread inline+spilled `NameTable` alongside `SITES`; `ContextualRenameInverter` uses
  `LookupMap`/`LookupSet`, borrows node spellings, and interns renamed names once before updating
  references; `RemoveUnusedCode` guards `polyfills` lookups with a 64-bit hash-bit mask.
- `rhino/js_string.rs`, `rhino/node.rs`, `rhino/node/snapshot.rs`: interned `JsString` entries
  keep a 24-bit pool ID in `Repr::Interned`'s three padding bytes (preserving the 24-byte layout)
  mapped to a permanent `&'static JsString` handle, and `PartialEq` is `#[inline]` comparing
  interned data pointers with a cold non-interned fallback. `Ast` replaces its 32-byte `NodeData`
  array with 8-byte `Ast::strings: Vec<Option<&'static JsString>>`, 8-byte `Ast::props`, sparse
  `Ast::other_kinds` for non-string payloads, and a 3-bit `NodeKindTag` packed into the top 3 bits
  of `NodeLinks::subtree_size_and_kind` (keeping `NodeLinks` 20 bytes and 13-bit cached subtree
  sizes up to 8190).
- `rhino/hamt_pmap.rs`, `jscomp/linked_flow_scope.rs`, `jscomp/flow_scope.rs`,
  `jscomp/type_inference.rs`: `HamtNode::children` uses `Option<Arc<[Arc<HamtNode<K, V>>]>>` so
  leaf nodes make no empty-slice heap allocation; `LinkedFlowScope` stores per-scope slot maps
  (`HamtPMap<JsString, Option<TypeId>>`) and `FlowSlot::Overlay(OverlaySlot)` by value instead of
  wrapping each overlay scope and slot in an `Arc`; `LatticeEquals::lattice_equals` downcasts the
  borrowed `dyn FlowScope` without cloning an `Arc`.
- `jscomp/syntactic_scope_cache.rs`, `jscomp/remove_unused_code.rs`, `jscomp/inline_variables.rs`,
  `jscomp/inline_object_literals.rs`, `jscomp/inline_functions.rs`,
  `jscomp/inline_and_collapse_properties.rs`, `jscomp/flow_sensitive_inline_variables.rs`:
  `SyntacticScopeCache::record_changes` propagates sparse `nested_stamps` / `nested_flag_stamps`
  for strict ancestors above changed `FUNCTION`/`SCRIPT` boundaries, making `DeepFunctionStamp` a
  `Copy` `(u32, u32)` checked in O(1) without walking subtrees and eliminating `nested_stamps` and
  `MAX_LEAF_NESTED_STAMPS` from `RemoveUnusedCode::LeafFunctionSummary`.
- `jscomp/node_traversal.rs`: `traverse_branch_static` recurses directly instead of through
  `WalkBranch::walk_branch` and reuses the token loaded for `createsBlockScope` when checking
  `is_block`. `jstype/template_type_replacer.rs` and `jscomp/inline_properties.rs` use `swap_remove`
  on their non-iterated cycle-detection sets.
- `rhino/rhino_string_pool.rs`, `jscomp/graph/linked_directed_graph.rs`,
  `jscomp/graph/linked_undirected_graph.rs`, `jscomp/reference_collector/clean_subtree.rs`,
  `jscomp/inline_variables.rs`, `jscomp/inline_object_literals.rs`,
  `jscomp/flow_sensitive_inline_variables.rs`: `RhinoStringPool` shards and parse-worker caches use
  flat `hashbrown::HashTable<JsString>`; `LinkedDirectedGraph`/`LinkedUndirectedGraph` index nodes
  in `LookupMap` while iterating `node_arena` in exact insertion order; `CleanSubtreeCache` uses
  `LookupMap` and O(1) `DeepFunctionStamp` (dropping `NestedStamps`); `HandledVarAnalyses` and the
  inliner clean-function caches use `LookupMap`.
- `rhino/js_string.rs` (`UnitsKey`), `jscomp/var_map.rs`, `jscomp/abstract_scope.rs`,
  `jscomp/typed_scope.rs`, `jscomp/linked_flow_scope.rs`, `jstype/union_type.rs`
  (`UnionAlternates`): `UnitsKey` lets `TypedScope::get_var_by_ref` and `LinkedFlowScope` look up
  the root of a qualified name directly by `&[u16]` slice without allocating a substring `JsString`;
  `FlowScopeJoinOp::join_flow` borrows `self.result` and `input` when joining; `get_alternates_inline`
  (`UnionAlternates`) returns up to 4 union alternates inline on the stack in hot read-only loops
  instead of cloning `Arc<Vec<TypeId>>` while keeping `UnionType::get_alternates`'s `Arc` identity.
- `jscomp/remove_unused_code.rs`, `jscomp/syntactic_scope_cache.rs`, `jscomp/check_side_effects.rs`,
  `jscomp/make_declared_names_unique.rs`: `LeafFunctionSummary` tracks `reads_flags` (set only when
  `may_have_side_effects` visits a call/new/tagged-template or `evaluates_to_local_value` reaches a
  `NEW`), so summaries that never read `SIDE_EFFECT_FLAGS`/`JSDOC_INFO` survive in-place flag
  updates (e.g. `PureFunctionIdentifier`) while `CLOSURE_RS_RUC_CACHE=verify` validates every hit;
  `may_have_side_effects` borrows `JSDocInfo` via `get_jsdoc_info_ref`; `CheckSideEffects::visit`
  checks `get_jsdoc_info_ref` before `is_qualified_name` and defers `is_simple_operator` until
  `!is_result_used`; `ContextualRenamer::get_unique_name` interns generated names once and
  `ContextualRenameInverter` skips conflict loops in scopes with no renamable variables.
- `jscomp/remove_unused_code/parallel_leaf.rs`, `jscomp/parallel_parse.rs`: `RemoveUnusedCode`
  pre-summarizes unsummarized leaf (and bottom-up nested function-expression) `FUNCTION` subtrees
  on worker threads using only `&Ast` before `drain_worklist` starts, populating the existing
  `RemoveUnusedCodeCache::summaries` table (including `required_pinned_props` for `this.prop`
  writes and `polyfill_mask = u128::MAX` for functions verified free of polyfill-matching
  spellings). Activated on large builds (>= 10 MB of source on Run 1, >= 1,024 changed functions
  via `SyntacticScopeCache::nodes_changed_since` on later runs) so smaller builds pay zero
  overhead; switch `CLOSURE_RS_RUC_PARALLEL_PREFILL=off|verify` (`verify` forces prefill and runs
  `verify_same_summary` on every hit). `Preparser` promotes inputs >= 200 KiB to the front of the
  worker claim order (descending by size, when not using `ImportQueue`) so large tail files start
  immediately while `take()` still returns ASTs in exact input order.
- `jscomp/compiler.rs`, `jscomp/parallel_parse.rs`, `jscomp/optimize_calls.rs`:
  `parallel_parse::start_early` starts parse workers at the end of `Compiler::init_chunks`
  (overlapping input parsing with source-map decoding and extern restoration;
  `CLOSURE_RS_EARLY_PREPARSE=off` restores the old start); `OptimizeCalls::UnitReferences` groups
  per-unit name and property references into flat `(keys, nodes)` slices on workers (`GroupedRefs`)
  and stores units in `LookupMap` so the serial merge probes each distinct spelling once per unit
  without cloning `JsString` on occupied entries (`CLOSURE_RS_OPTIMIZE_CALLS_CACHE=verify`). Helper
  threads read only what can be read again (`SourceFile::can_be_read_again`: code in memory or a
  regular file, not below `/dev` or `/proc`, links followed). A pipe, a FIFO or `/dev/stdin` is left
  to the compiler thread, which reads it once, where Java does, and keeps the text as Java's
  `SourceFile` does. To find externs that a snapshot replaces, only the bundled externs are read;
  their code is in memory. Golden case: `extern-from-stdin-read-once`.
- `parsing/parser/*`, `parsing/ir_factory.rs`, `parsing/js_doc_info_parser.rs`,
  `parsing/js_doc_token_stream.rs`, `rhino/jscomp_parsing_parser/util/source_position.rs`:
  `SourceFileId` uses `NonZeroU32` (`SourcePosition` 16B, `SourceRange` 32B); `Parser` allocates
  ephemeral parse trees in a flat per-parse `ParseTreeArena` (`48B` `Copy` `ParseTree` with
  `NonZeroU32` `TreeId`/`IdentId`/`TokenId` handles and flat child/ident/token slabs) instead of
  `Rc<ParseTree>` + `Box<XTree>`; `Scanner` uses jump-table scanning, zero-alloc source-backed
  literals (`TokenData::SourceLiteral`), ASCII `&[u16]` identifier/keyword fast paths, a direct
  `CommentStore` without cloning `Vec<Comment>`, and skips allocating `SourceRange`/`JsString` for
  discarded non-JSDoc comments when `!preserve_non_jsdoc_comments` (scanning
  `//# sourceMappingURL=` directly on `&[u16]`); `IRFactory` and `JSDocInfoParser` cache comment
  bounds, stack-validate short parameter lists, normalize numbers/strings on `&[u16]`, and fast-path
  prose-only JSDoc comments.
- `rhino/rhino_string_pool.rs`, `jscomp/parallel_parse.rs`, `jscomp/compiler_executor.rs`:
  `parallel_parse::work` keeps one `RhinoStringPool::with_thread_cache` per worker thread across all
  jobs (instead of per file) and `CompilerExecutor` scopes a re-entrant thread cache on the compiler
  thread; `hash_units` hashes 4 UTF-16 code units per `u64` word. `run_scoped_indexed` and
  `run_scoped_for_each` execute work on the calling thread alongside up to `worker_count - 1`
  helpers (`helper_threads::run_on_threads`); `Preparser::start_jobs` scales parse workers by
  on-disk source bytes (skipping background workers below `200 KiB`);
  `parallel_thread_count_for_chars` and `root_source_chars` gate intra-pass parallelism on actual
  user-code source size rather than total `Ast::node_count()`.
- `jscomp/code_generator.rs`, `jscomp/code_consumer.rs`, `jscomp/code_printer.rs`:
  `CodeGenerator::add_expr` omits unconditional O(N) `get_child_count`; `print_leading_comments_in_order`
  short-circuits before reading/cloning comment `Arc`s when comment printing is off; `CodeConsumer`
  provides zero-alloc `append_ascii`/`add_ascii`/`add_constant_ascii` and stack-formatted integer
  emission; `MappedCodePrinter` records `line_lengths` incrementally.
- `jscomp/es6_rewrite_block_scoped_declaration.rs`, `jscomp/rewrite_polyfills.rs`,
  `jscomp/polyfill_usage_finder.rs`, `jscomp/pass_gates.rs`, `jscomp/j2cl_checks_pass.rs`,
  `jscomp/remove_property_renaming_calls.rs`, `jscomp/closure_code_removal.rs`,
  `jscomp/const_check.rs`, `jscomp/peephole_transpilations_pass.rs`,
  `jscomp/graph/graph_coloring.rs`, `jscomp/global_namespace.rs`,
  `jscomp/inline_and_collapse_properties.rs`,
  `jscomp/concretize_static_inheritance_for_inlining.rs`: `Es6RewriteBlockScopedDeclaration` gates
  on arena `LET|CONST|FOR_OF`, collects declarations in parallel, and prunes/skips `LoopClosureTransformer` (`CLOSURE_RS_BLOCK_SCOPED_FAST=off|verify`);
  `PolyfillUsageFinder`/`RewritePolyfills` use `LookupMap`/`LookupSet`, 256-bit Bloom masks,
  precomputed `FeatureSet`, memoized iterator-color checks, and parallel per-script scans
  (`CLOSURE_RS_POLYFILL_FAST=off|verify`); `J2clChecksPass` exits early without type checking or
  matching files (`CLOSURE_RS_J2CL_CHECKS_WALK=off|verify`); `removePropertyRenamingCalls` gates on
  `Token::CALL` and scans in parallel (`CLOSURE_RS_REMOVE_PROP_RENAME_FAST=off|verify`);
  `ClosureCodeRemoval` splits abstract/assert gates and scans in parallel; `ConstCheck` skips
  unchanged bundled externs and scans scripts in parallel (`CLOSURE_RS_CONST_CHECK_FAST=off|verify`);
  `PeepholeTranspilationsPass` uses per-script `TokenMask` and parallel scans
  (`CLOSURE_RS_PEEPHOLE_TRANSPILATIONS_FAST=off|verify`); `GreedyGraphColoring` compacts its worklist
  in place in O(N); `BuildGlobalNamespace` defers `t.get_scope()` behind token/qname/watched-root
  filters (`CLOSURE_RS_GLOBAL_NAMESPACE_FAST=off|verify`); `RewriteSimpleDestructuringAliases` gates
  on `DESTRUCTURING_LHS` + `CONST`.
- `jscomp/check_side_effects.rs`, `jscomp/infer_consts.rs`, `jscomp/strict_mode_check.rs`,
  `jscomp/check_reg_exp.rs`, `jscomp/check_jsdoc.rs`, `jscomp/compiler.rs`,
  `jscomp/inline_variables.rs`, `jscomp/reference_collector.rs`,
  `jscomp/reference_collector/leaf_screen.rs`, `jscomp/reference_collector/function_body.rs`,
  `jscomp/variable_reference_check.rs`, `jscomp/rename_vars.rs`, `jscomp/rename_properties.rs`:
  `CheckSideEffects::protect_side_effects` records injected `JSCOMPILER_PRESERVE` nodes
  (`SideEffectProtections`) so `InferConstsHandoff` and `CheckLookahead::check_reg_exp` survive
  side-effect protection and `StripProtection` skips full-tree walks (`CLOSURE_RS_STRIP_PROTECTION_FAST=off|verify`);
  `HandoffBuilder` excludes only extern-conflicting globals instead of aborting local functions;
  `CheckJSDoc` borrows `&JSDocInfo` and skips JSDoc validators when absent; `traverse_leading`
  parallelizes across scripts (`CLOSURE_RS_CHECKS_PARALLEL=off|verify`); `InlineVariables` enables
  `clean_subtree_cache` and parallel `leaf_screen` precompute in `Mode::LOCALS_ONLY` and
  `Mode::CONSTANTS_ONLY`; `VariableReferenceCheck` and `InferConsts` analyze leaf functions in
  parallel from `FunctionBodySites` (`CLOSURE_RS_VRC_PARALLEL_LEAF=off|verify`); `RenameVars` uses
  an O(1) `scope_base_offset` stack and parallel batch collection (`CLOSURE_RS_RENAME_VARS_PARALLEL=off|verify`);
  `RenameProperties` scans scripts in parallel with `LookupSet` (`CLOSURE_RS_RENAME_PROPS_PARALLEL=off|verify`).
- `jscomp/remove_unused_code.rs`, `jscomp/remove_unused_code/parallel_leaf.rs`,
  `jscomp/inline_functions.rs`, `jscomp/optimize_calls.rs`, `jscomp/inline_object_literals.rs`:
  `RemoveUnusedCode` stores `u32` prop IDs in `LeafRecorder`, caches per-`ScopeId` outer-var
  resolutions, splits large top-level IIFEs/UMD factories into balanced parallel prefill work units,
  and expands parallel `CleanRun` verification; `InlineFunctions` adds `HAS_LOCAL_NAMES`
  fast-reject, attaches 64/4096-bit name Bloom masks to `CachedReferenceUnit` with parallel event
  filtering, and splits large top-level IIFEs into finer cache units; `OptimizeCalls` splits large
  top-level IIFEs and merges large reference buckets in parallel; `InlineObjectLiterals` caches
  clean nested functions (`CLOSURE_RS_IOL_NESTED_CLEAN=off|verify`) and pre-screens uncached leaf
  functions. A function is kept as clean only if no object literal in it is assigned to a variable
  from outside it. That is read from the list of the object literals
  (`CandidateNames::assigned_names`), not learned while traversing: a replayed body does not visit
  them. `verify` also checks, when a variable is split, that no assignment to it lies in a function
  kept as clean.
- `jscomp/peephole_optimizations_pass.rs`, `jscomp/peephole_fold_constants.rs`,
  `jscomp/peephole_substitute_alternate_syntax.rs`, `jscomp/default_pass_config.rs`,
  `jscomp/normalize.rs`, `jscomp/make_declared_names_unique.rs`,
  `jscomp/pure_function_identifier.rs`, `jscomp/analyze_prototype_properties.rs`:
  `PeepholeOptimizationsPass` tightens inline `CandidateRules` filters, omits
  `OptimizeLetAndConstPeephole` without `LET`/`CONST`, shares `PeepholeFixpoint` across passes with
  matching rule sets, and pre-screens statements in parallel (`CLOSURE_RS_PEEPHOLE_PRESCREEN=off|verify`);
  `Normalize` uses `FlatContextualRenamer` (`LookupMap` + flat slice stack), fuses `BLOCK` child
  scans, and parallelizes Pass 2 (`CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=off|verify`);
  `ContextualRenameInverter` skips `$jscomp$`-free subtrees and runs in parallel
  (`CLOSURE_RS_INVERT_RENAME_PARALLEL=off|verify`); `PureFunctionIdentifier` avoids LHS `Vec`
  allocations on simple assignments and parallelizes body analysis (`CLOSURE_RS_PFI_PARALLEL=off|verify`);
  `AnalyzePrototypeProperties` pre-scans uncached scripts and sub-IIFE chunks in parallel into
  `UnitLog`s replayed in traversal order.
- `jstype/template_type_replacer.rs`, `jstype/union_type.rs`, `jstype/property_map.rs`,
  `jstype/subtype_checker.rs`, `jstype/js_type_registry.rs`, `jstype/js_type_registry/snapshot.rs`,
  `jstype/js_type.rs`, `jscomp/type_inference.rs`, `jscomp/module_import_resolver.rs`,
  `jscomp/typed_scope_creator.rs`, `jscomp/type_check.rs`, `jscomp/check_access_controls.rs`,
  `jscomp/serialization/{color_pool,convert_types_to_colors,js_type_reconserializer,serialize_types_to_pointers}.rs`,
  `sourcemap/{source_map_generator_v3,util,base64_vlq}.rs`, `jscomp/source_map.rs`,
  `jscomp/compiler.rs`, `cli/{abstract_command_line_runner,java_io}.rs`: `TemplateTypeReplacer`
  uses an RAII drop guard and inline `[TypeId; 8]` cycle set instead of `catch_unwind`;
  `UnionTypeBuilder` and `UnionTypeData` inline `<= 4` alternates; `PropertyMap` uses a compact
  `PropertyTable` (`Empty | Small(<=4) | Large(LookupMap)`) and lazy `OnceLock` `KeyCache`;
  `SubtypeChecker` borrows template maps lazily and fuses slot lookups; `TypeInference` caches ES
  module namespace export updates via `TypedScopeArena::watch` (`CLOSURE_RS_MODULE_EXPORT_CACHE=off|verify`);
  single-shard in-memory `ConvertTypesToColors` lowers directly into `ColorPool` without protobuf
  round-tripping (`CLOSURE_RS_DIRECT_COLOR_POOL=off|verify`); V3 source maps for large chunks build
  and VLQ-encode line-separated slices in parallel (`CLOSURE_RS_PARALLEL_SOURCEMAP=off|verify`),
  escape on-disk UTF-8 `sourcesContent` directly without UTF-16 decoding or retaining source code,
  and write `HeldCode::Narrow` bytes directly (`JavaAppendable::append_latin1`).
- `rhino/node.rs`, `rhino/node/{snapshot,typed_snapshot}.rs`, `rhino/rhino_string_pool.rs`,
  `parsing/extern_snapshot.rs`, `jscomp/build.rs`, `jscomp/source_file/bundled_externs.rs`,
  `jscomp/compiler_input.rs`, `jscomp/declared_global_externs_on_window.rs`: `Ast` uses
  `SUBTREE_SIZE_MASK` (`8191`) as a sentinel into sparse `large_subtree_sizes: LookupMap<NodeId, u32>`
  with parallel cold script sizing (`CLOSURE_RS_LARGE_SUBTREE_CACHE=off|verify`), stores
  `Prop::SOURCE_FILE` inline as `Vec<u16>` + `source_file_table`. `build.rs` packs the 128
  bundled browser externs into a single
  zero-serde `bundled_externs_fast.bin` (its format: `FastBundle`, below) and skips `LoadedProps` when type checking/inference is disabled
  (`CLOSURE_RS_FAST_EXTERN_LOAD=off|verify`); `DeclaredGlobalExternsOnWindow` hoists its suppression
  set to a `LazyLock` and uses a shallow direct walker.
- `rhino/hamt_pmap.rs`, `jscomp/{linked_flow_scope,type_inference,control_flow_analysis}.rs`,
  `jscomp/typed_scope_creator/typed_externs.rs`, `jstype/js_type_registry.rs`,
  `jstype/js_type_registry/snapshot.rs`: `HamtPMap` supports copy-on-write in-place mutation when
  `Arc::strong_count == 1`; `TypeInference` uses concrete `Arc<LinkedFlowScope>`, 64-bit
  `qualified_overlay_roots` Bloom masks, and linear extern prototype fast paths
  (`CLOSURE_RS_COW_FLOW_SCOPE=off|verify`); `LastGraphSizes` uses thread-local `LookupMap`;
  `typed_externs::check`/`restore` performs direct structural pre-state verification, guards
  `shared`/`queried`/`forward_declared` decoding, uses a 1-byte varint fast path, and skips
  unchanged linear `BundledScript` externs in `global_inference_cfg`.
- `jscomp/disambiguate/*`, `jscomp/{type_check,infer_js_doc_info}.rs`,
  `jscomp/serialization/{runtime_libraries,convert_types_to_colors,color_pool,js_type_color_id_hasher}.rs`:
  `DisambiguateProperties` performs compact-mode JS pre-graph candidate invalidation, builds a
  targeted `ColorGraph` over surviving candidates and their transitive hierarchy, skips provably
  unchanged `GatherGetterAndSetterProperties::update`, and uses `LookupMap` for `raw_cache`
  (`CLOSURE_RS_FAST_DISAMBIGUATE=off|verify`); `TypeCheck` and `InferJSDocInfo` fast-path unchanged
  bundled extern declarations (`CLOSURE_RS_SKIP_EXTERN_TYPECHECK=off|verify`); `RuntimeLibraries`
  defers untyped `StringPoolProto`/`ExternsSummary` decoding behind `OnceLock` and caches decoded
  shards, `JSTypeColorIdHasher` fast-paths standard/extern IDs, and untyped `RemoveTypes` scans
  large roots in parallel (`CLOSURE_RS_FAST_TYPES_TO_COLORS=off|verify`).
- `jscomp/reference_collector.rs`, `jscomp/reference_collector/{clean_subtree,function_body}.rs`,
  `jscomp/{inline_variables,variable_reference_check,infer_consts}.rs`: `clean_subtree` releases
  dirty `FunctionFrame` maps and tracks `visible_clean_frames` (`CLOSURE_RS_RC_DIRTY_FRAME_SKIP=off|verify`),
  with per-script `ExternsReferenceSummary` skipping; `InlineVariables` rejects non-inlinable extern
  and pure-exported vars in `needs_variable` and skips read-saturated outer reads
  (`CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=off|verify`); `InferConsts` uses a 4096-bit Bloom and
  reverse-BFS hoisted reachability; `VariableReferenceCheck` skips bundled extern non-decl refs,
  deduplicates read-only `free_refs`, and extends bottom-up parallel leaf analysis to height 2
  (`CLOSURE_RS_VRC_PARALLEL_LEAF=off|verify`).
- `jscomp/{function_vars,flow_sensitive_inline_variables,coalesce_variable_names,dead_assignments_elimination}.rs`:
  `FlowSensitiveInlineVariables` computes exact `FsivPlan` candidates in one parallel `&Ast` +
  immutable `AstAnalyzer` pass with giant-IIFE splitting (`CLOSURE_RS_FSIV_PARALLEL=off|verify`);
  `CoalesceVariableNames` applies normalized merges via scope-free `DirectPlan`/`DirectColoring`
  without `SyntacticScope`/`MemoizedScopeCreator` (`CLOSURE_RS_COALESCE_DIRECT_APPLY=off|verify`);
  `DeadAssignmentsElimination` computes exact `DaePlan` targets on `&Ast` workers
  (`CLOSURE_RS_DAE_PARALLEL=off|verify`).
- `jscomp/remove_unused_code.rs`, `jscomp/remove_unused_code/parallel_leaf.rs`,
  `jscomp/peephole_optimizations_pass.rs`: `RemoveUnusedCode` replaces `replay_scope_cache`
  swapping with an MRU/flat scope table + cross-run `ResolvedOuter`, passes `&prop_universe` to
  workers for zero-clone `u32` prop IDs, widens `summarize_leaf` (`INSTANCEOF`, hoisted `FUNCTION`,
  simple outer/this assigns), narrows `flag_round` invalidation via `flag_checks`, and preserves
  `prefill_mark` across accessor changes; `PeepholeOptimizationsPass` generalizes IIFE splitting,
  tightens sound `node_may_change`, donates `MARK_LATE_CLEAN` marks into `latePeepholeOptimizations`,
  and enables Round 2 parallel prescreening (`CLOSURE_RS_PEEPHOLE_PRESCREEN=off|verify`).
- `jscomp/{parallel_parse,compiler_input,source_information_annotator,compiler,variable_map}.rs`,
  `sourcemap/{source_map_consumer_v3,source_map_object_parser,source_map_json_lexer,source_map_object,source_map_generator_v3,java_string}.rs`,
  `cli/{abstract_command_line_runner,command_line_runner}.rs`: `start_early` shares decoded source
  and prebuilt `SimpleDependencyInfo` via `take_unified` (`CLOSURE_RS_UNIFIED_PREPARSE=off|verify`),
  runs iterative `SourceInformationAnnotator::annotate_ast` inside preparse workers for
  `DevMode::OFF` (`CLOSURE_RS_PARALLEL_SRCINFO=off|verify`), and overlaps `PRUNE` builds `>= 200
  KiB`; input source maps use streaming `parse_fast_for_consumer` with `Gson` error fallback
  (`CLOSURE_RS_FAST_INPUT_SOURCEMAP=off|verify`); `ParallelV3` adds intra-script slicing,
  single-binary `HeldCode::Narrow` streaming, and chunk parallel streaming (32 chunks at a time, for
  the limit on open files; if a file of them is a pipe, the same as another one or cannot be opened,
  the rest is written one chunk after another as in Java, so that the chunks before an error are
  complete, `cli/tests/output_pipes_cli_test.rs`); `VariableMap::to_bytes` streams escaped UTF-8
  directly; `CommandLineRunner::walk_files` hoists `current_dir()`.
- `jscomp/{code_generator,code_printer,code_consumer}.rs`,
  `jscomp/{convert_to_dotted_properties,collapse_variable_declarations,rename_labels,collapse_anonymous_functions,gather_raw_exports,inject_transpilation_runtime_libraries,process_closure_primitives,gather_getter_and_setter_properties,inline_properties}.rs`:
  `CodeGenerator<'a, C: CodeConsumer + ?Sized>` monomorphizes `CompactCodePrinter`,
  `PrettyCodePrinter`, and size estimators without double dynamic dispatch; 9 quick AST passes use
  user-code-gated parallel direct `&Ast` walks, `Feature::CLASSES` gating, direct extern-property
  probing, and pre-reduced unit logs (`CLOSURE_RS_QUICK_PASSES_FAST=off|verify`).
- `jscomp/{global_namespace,inline_and_collapse_properties,process_defines,cross_chunk_code_motion,cross_chunk_reference_collector,cross_chunk_method_motion}.rs`:
  `WatchedRootsFilter` skips disjoint bundled externs, uses sparse `LookupSet` for `< 4096` hits,
  and tracks `PARAM_LIST` shadowing (`CLOSURE_RS_GLOBAL_NAMESPACE_FAST=off|verify`); `InlineAliases`
  and `MODULE_EXPORT` collapsing extract candidate roots to build filtered `GlobalNamespace`s
  (`CLOSURE_RS_INLINE_ALIASES_FILTERED=off|verify`); `CrossChunkCodeMotion` skips non-movable graphs
  and runs a parallel direct collector (`CLOSURE_RS_CCCM_FAST=off|verify`); `CrossChunkMethodMotion`
  pre-scans non-leaf chunks in parallel (`CLOSURE_RS_CCMM_PRESCAN=off|verify`).
- `jscomp/{optimize_calls,optimize_parameters,optimize_returns,pure_function_identifier}.rs`,
  `jscomp/{normalize,make_declared_names_unique,var_check,denormalize}.rs`,
  `jscomp/{inline_functions,inline_object_literals,inline_simple_methods,dead_property_assignment_elimination}.rs`:
  `OptimizeCalls` interns persistent `u32` symbol IDs with parallel radix merge and incremental
  reuse, while `OptimizeParameters`/`OptimizeReturns` pre-screen candidates in parallel
  (`CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=off|verify`); `PureFunctionIdentifier` generalizes IIFE
  splitting and parallelizes call-flag marking; `Normalize` Pass 1 uses a scope-free walker and
  parallel pre-scanner (`CLOSURE_RS_NORMALIZE_PASS1_FAST=off|verify`), `ContextualRenameInverter`
  tracks `renamable_declared_variable_infos` and splits giant IIFEs (`CLOSURE_RS_INVERT_RENAME_FAST=off|verify`),
  `VarCheck` extends parallel `&Ast` checking to normal `checkVars` (`CLOSURE_RS_VARCHECK_PARALLEL=off|verify`),
  and `Denormalize` parallelizes Pass 1 and scope-free per-function Pass 2 (`CLOSURE_RS_DENORMALIZE_PARALLEL=off|verify`);
  `InlineFunctions` broadens IIFE splitting, prefills full `FunctionFacts` in parallel, caches
  `ast_sizes`, and pre-screens call sites in parallel (`CLOSURE_RS_INLINE_CALLSITE_PRESCREEN=off|verify`);
  `InlineObjectLiterals` adds bottom-up clean screening and dry-run skipping, `InlineSimpleMethods`
  pre-reduces unit logs with callee Bloom masks (`CLOSURE_RS_INLINE_SIMPLE_METHODS_CACHE=off|verify`),
  and `DeadPropertyAssignmentElimination` tracks changed scopes incrementally (`CLOSURE_RS_DPAE_FAST=off|verify`).
- `rhino/{js_string,rhino_string_pool,node,node/snapshot}.rs`,
  `parsing/parser/{line_number_scanner,scanner,parser}.rs`,
  `sourcemap/{base64_vlq,source_map_generator_v3}.rs`,
  `jscomp/deps/{js_file_line_parser,js_file_line_parser/lines,js_file_regex_parser,module_names}.rs`,
  `jscomp/modules/es_module_processor.rs`,
  `jscomp/{es6_rewrite_modules,polyfill_usage_finder,source_map,code_consumer,code_printer,code_generator}.rs`:
  zero-alloc UTF-16 dep scanner (`CLOSURE_RS_FAST_DEP_SCAN=off|verify`), direct `&Ast`
  mutable-export pre-scan (`CLOSURE_RS_FAST_MUTABLE_EXPORTS=off|verify`), inline `0..=8191`
  `NodeKindTag::InlineNumber`, interned `OriginalNameId` and SplitMix64+`ASCII1` `RhinoStringPool`
  caching, single-shot `FastBundle` pre-reservation, borrow-based `SourceMapResolver`/`MappingNames`/
  stack `Base64VLQ::encode_into_slice`, and `CodeGenerator`/`FastGuardedScanner`/`Parser` hot-path
  splits.
- `jscomp/{peephole_optimizations_pass,peephole_remove_dead_code,peephole_minimize_conditions,peephole_fold_constants,peephole_collect_property_assignments,peephole_substitute_alternate_syntax,exploit_assigns,ast_analyzer}.rs`:
  whole function-body `BLOCK` fixpoint/prescreen skipping with `DeepFunctionStamp` reuse
  (`CLOSURE_RS_PEEPHOLE_FN_BODY_SKIP=off|verify`), per-token prescreen tables and tightened
  `CandidateRules`/`node_may_change`, `PeepholeRemoveDeadCode` zero-alloc comma cache
  (`CLOSURE_RS_RDC_COMMA_CACHE=off|verify`) and trivial side-effect fast paths, stack-only
  `PeepholeMinimizeConditions` cost pre-screen (`CLOSURE_RS_MIN_COND_FAST=off|verify`), single-spine
  `ExploitAssigns`, and borrowed-string/single-flag `AstAnalyzer` and `PeepholeFoldConstants` fast
  rejects.
- `jscomp/{must_be_reaching_variable_def,maybe_reaching_variable_use,live_variables_analysis,data_flow_analysis,control_flow_graph,control_flow_analysis,function_vars,flow_sensitive_inline_variables,dead_assignments_elimination,coalesce_variable_names,normalize,make_declared_names_unique,denormalize,rename_vars,rename_properties,check_unreachable_code,check_missing_return}.rs`,
  `jscomp/graph/{check_paths_between_nodes,linked_directed_graph}.rs`:
  dense `Vec<u32>` `MustDef` (`CLOSURE_RS_DENSE_MUST_DEF=off|verify`) and `MaybeUse`
  (`CLOSURE_RS_DENSE_MAYBE_USE=off|verify`) lattices, cached `Vec<u128>` `LiveVariablesAnalysis`
  borrowing `&FunctionVars` (`CLOSURE_RS_FAST_LIVENESS=off|verify`), a `BinaryHeap` fallback for the DFA worklist,
  read-only `Vec<u8>`/`Vec<bool>` CFG path and reachability checks, deduplicated change-scope
  reporting and worker batch dedup in `RenameVars`/`RenameProperties`/`ContextualRenameInverter`/
  `Denormalize`, and two-phase no-separator parallel string interning in `Normalize` Pass 1.
- `jstype/{function_type,js_type,js_type_registry,js_type_registry/snapshot,object_type,property,property_map,prototype_object_type,union_type}.rs`,
  `jscomp/{typed_scope,typed_scope_creator,typed_scope_creator/typed_externs,var_map,linked_flow_scope,type_inference,type_check,infer_js_doc_info,check_access_controls}.rs`,
  `jscomp/disambiguate/{disambiguate_properties,color_find_property_references,cluster_propagator,ambiguate_properties}.rs`,
  `jscomp/serialization/{convert_types_to_colors,color_pool,js_type_reconserializer,serialize_types_to_pointers,string_pool,runtime_libraries}.rs`:
  single-pass `DisambiguateProperties`/`CompactExternCollector`/zero-extern single-cluster exit
  (`CLOSURE_RS_FAST_DISAMBIGUATE=off|verify`) and `AmbiguateProperties` fast path
  (`CLOSURE_RS_FAST_AMBIGUATE=off|verify`), parallel `HAS_TYPES` `UntypedScanPlan` + zero-copy
  stack-interned `StringPool` + `SingleShardDirectReconciler`
  (`CLOSURE_RS_FAST_TYPES_TO_COLORS`/`DIRECT_COLOR_POOL=off|verify`), bundled-extern
  `CheckAccessControls` skip and memoized prototype walks (`CLOSURE_RS_FAST_ACCESS_CONTROLS=off|verify`),
  1-byte `JSTypeData::unknown_state` + single-walk property lookup + non-empty `TypedScope` parent
  skip links, memoized `add_missing_interface_properties` + expanded linear-extern inference, and
  warning-guard-gated `TypeCheck` missing-property fast skips.
- `jscomp/{function_injector,inline_functions,devirtualize_methods,inline_simple_methods,optimize_calls,optimize_returns,optimize_parameters,pure_function_identifier,inline_object_literals,global_namespace,cross_chunk_reference_collector,inline_properties}.rs`:
  cached `ExpressionDecomposer` and scope-free/`NeedsDecomposerOnly` `InlineFunctions`
  prescreening, parallel read-only `DevirtualizeMethods` screening
  (`CLOSURE_RS_DEVIRTUALIZE_PARALLEL=off|verify`) with fused disqualifying-body and precomputed
  chunk checks, chunked `InlineSimpleMethods` units with persistent L1 extern Bloom, statement-only
  `OptimizeReturns` filtering + pre-interned `IdSymRecorder`/Bloom `ReferenceMapBuilder` + inline
  64-bit `OptimizeParameters`, 500K-char parallel `PureFunctionIdentifier` with accessor Bloom,
  clean-cache early-stop `InlineObjectLiterals`, recursive `GlobalNamespace`/`CrossChunkReferenceCollector`
  scanners, and single-dispatch `InlineProperties` with cached 64K-bit extern Bloom.
- `jscomp/{syntactic_scope_cache,scope,basic_block,reference,reference_collector,inline_variables,variable_reference_check,infer_consts}.rs`,
  `jscomp/reference_collector/{function_body,clean_subtree,leaf_screen}.rs`:
  paired `NodeStamp` and rolling `RootChangeLog` + `fn_decl_names` reuse in `SyntacticScopeCache`,
  L1 16B `Copy` `ScopeLookupCache` with `lookup_gen` and inlined `ScopeId` accessors, unified
  `FunctionReferenceCache` with table-driven tail-looping `FunctionBodySites`/`NameTable` and
  parallel high-height/non-leaf `collect_delegating`, L2 present-bitset/flag-surviving/
  `ScreenedNegative` `CleanSubtreeCache` with per-cache `last_screen_mark`, deferred pure
  `EnterEmptyScope` replay, cached leaf `first_names` in `MissingGlobalsBehavior`, and
  `InlineVariables`/`VariableReferenceCheck` hot-loop fast paths.
- `jscomp/{gather_getter_and_setter_properties,remove_unused_code,remove_unused_code/parallel_leaf}.rs`:
  per-script/whole-root `GetterSetterCache` (`CLOSURE_RS_GATHER_ACCESSORS_CACHE=off|verify`) with
  post-optimization bypass and monomorphized `walk_nonleaf_inner`, plus `RemoveUnusedCode`
  O(depth) guarded-polyfill screener (`CLOSURE_RS_RUC_GUARD_FAST=off|verify`), dense `prop_id`
  removable/pinning tables (`CLOSURE_RS_RUC_DENSE_PROPS=off`), SIMPLE-mode polyfill witness
  summaries (`CLOSURE_RS_RUC_POLYFILL_SUMMARY=off`), epoch-based summary stamp sync, and fixed
  `&JsString` `LeafSimScratch::prop_cache`.
- `cli/{abstract_command_line_runner,java_io}.rs`,
  `jscomp/{compiler,code_printer,source_map,pure_function_identifier,optimize_calls,inline_functions,function_injector,inline_simple_methods,global_namespace,normalize,function_vars,coalesce_variable_names,flow_sensitive_inline_variables,dead_assignments_elimination,node_util,coding_conventions}.rs`,
  `rhino/{js_string,node,node/snapshot,qualified_name}.rs`,
  `sourcemap/{source_map_generator_v3,util}.rs`:
  parallelized chunk codegen narrowing, sourcemap/name-map emission, and PFI def-population with
  dense reverse-call graphs; `interned_pool_id` bitsets (`OptimizeCalls`/`InlineSimpleMethods`/
  `InlineFunctions`/`GlobalNamespace`), shared `Normalize` global-const caching and zero-alloc
  `FunctionVars` capture walks, incremental `NodeId::get_qualified_name` hashing, and
  `root_chars`-scaled extern-walk worker caps to cut peak RSS.
- `jstype/{arrow_type,function_type,js_type_registry,js_type_registry/snapshot,object_type,property,property_map,subtype_checker}.rs`,
  `jscomp/{type_inference,type_inference_pass,linked_flow_scope,typed_scope,typed_scope_creator,typed_scope_creator/typed_externs,type_check,infer_js_doc_info,check_access_controls}.rs`,
  `jscomp/serialization/{color_pool,convert_types_to_colors,js_type_reconserializer,serialize_types_to_pointers}.rs`:
  structured acyclic function inference (`CLOSURE_RS_ACYCLIC_INFERENCE=off|verify`), compact
  small-map COW `LinkedFlowScope` and qualified-property Bloom guards, `LookupMap` single-probe var
  tracking and compact `ReservedNames` in `TypedScopeCreator`, zero-alloc `TypeCheck` call/property/
  arity fast paths and `SubtypeChecker` primitive/variance shortcuts, and lazy `runtime_libs`
  colors + filtered own-property sorting + parallel LPT `SerializeTypesToPointers` scanning.
- `jscomp/{inline_object_literals,inline_variables,infer_consts,reference_collector,syntactic_scope_cache,syntactic_scope_creator,scope}.rs`,
  `jscomp/reference_collector/{clean_subtree,function_body,leaf_screen}.rs`: per-scope
  active-candidate screening (`CLOSURE_RS_IOL_SCOPED_SKIP=off|verify`) and parallel global-hoisted
  reachability in `InlineObjectLiterals`, flag-sensitive selective eviction + lvalue-bit clean-skip
  bypass + direct-mapped `KeptVarMeta` + replay delegation skips in
  `InlineVariables`/`ReferenceCollector`, nested-block parallel VRC/`InferConsts` +
  extern-redeclared global summaries, fused `SyntacticScopeCache::record_changes` + compact ~1.25×
  column growth + 4B `NodeFlagStamp`, and fast-scan `SyntacticScopeCreator` + 2-bit Bloom / enlarged
  `ScopeLookupCache`. The screening counts names by spelling; whether a variable is collected is
  decided by the variable itself (`active_vars`), so a hoisted function with the name of a candidate
  is not split. A function is passed over as a whole only where no scope around it declares a
  candidate, blocks of a script included.
- `jscomp/{peephole_optimizations_pass,peephole_minimize_conditions,peephole_remove_dead_code,peephole_collect_property_assignments}.rs`:
  zero-drain `FixpointRun::holds` with O(1) current-round bypass, `MARK_DEEP` nested-function
  sealing, inline clean-child/leaf skipping in `PeepWalker`, dynamic chunked parallel prescreening
  with `MinimizedCondition`/exact-exit/conditional-after-assign predicates, zero-drain
  `StatementSideEffects`/`comma_cache` + fast `try_optimize_block` in `PeepholeRemoveDeadCode`, and
  O(1) `PRECEDENCE_TABLE` + unoptimized fast paths in `PeepholeMinimizeConditions`.
- `jscomp/{remove_unused_code,remove_unused_code/parallel_leaf,gather_getter_and_setter_properties}.rs`:
  bounded flat-CSR property-gated `StagedSummary` replays (`CLOSURE_RS_RUC_STAGED=off|verify`) with
  unified O(1) `prop_waiters` and O(K) zero-hash `DeferredFn` checking, ADVANCED polyfill witnesses
  + non-exported class `LeafRecorder` support, persistent per-worker `LeafSimScratch`
  (`run_scoped_with_state`) with merged Bloom-guarded `LocalScope` + empty block-scope elision, and
  length-screened/monomorphized `GatherGetterAndSetterProperties::walk_nonleaf_inner`.
- `rhino/{js_doc_info,node,node/snapshot}.rs`,
  `jscomp/{evaluation_order,must_be_reaching_variable_def,maybe_reaching_variable_use,flow_sensitive_inline_variables,variable_reference_check,pure_function_identifier,optimize_parameters,ijs/ijs_manifest}.rs`:
  `Prop::SCRIPT_JSDOC_TAGS` sits in `UNTRACKED_DATA_PROPS_MASK` and serializes `JSDocInfo::SeenTags`
  directly in `node/snapshot.rs` so bundled extern snapshots stay active; `Node::is_private_identifier`
  guards `is_private_name` with the token-kind bit-check; `EvaluationOrder` uses an `#[inline]`
  parent-token fast path across dense/AST DFA and parallel FSIV; `VariableReferenceCheck` skips
  `PrivateMemberReferenceCheck` outside `Token::CLASS_MEMBERS`; `PureFunctionIdentifier` propagates
  `returns_non_local` through parallel workers and verify mode; `IjsManifest` avoids per-line
  allocations via `Cow<str>`.
- `rhino/{token,node,node/snapshot}.rs` use a byte for the token and a byte for subtree token
  groups within the existing 20-byte links. The subtree size walk computes both summaries.
  Edits invalidate them together, and unsized nodes conservatively allow every group.
  `CLOSURE_RS_LARGE_SUBTREE_CACHE=verify` recomputes both. The function, declaration,
  assignment, call and accessor scans in `jscomp` skip branches only when the group is
  absent. Parallel sizing workers reuse a stack for suspended ancestors across scripts.
  When `jscomp/peephole_optimizations_pass.rs` only needs nested change scopes, it skips
  subtrees that contain neither a function nor a script.
- `jscomp/{function_vars,syntactic_scope_cache}.rs` record ordered declarations and per-scope
  counts in one pass, and exchange empty buffers with the arena when draining change logs.
  Coalescing skips functions with only plain parameter bindings below the variable limit.
  The scope cache rechecks declared function names only after an edit in the subtree.
- `rhino/js_string.rs` exposes the same cached key used by `Hash` to the spelling tables and
  Bloom filters in `jscomp/{scope,typed_scope,syntactic_scope_creator,reference_collector/function_body,
  function_vars,flow_sensitive_inline_variables,inline_functions,remove_unused_code}`.
  The exact spelling still determines identity. Java-visible hashes still use `hash_code`.
- `jscomp/{compiler,global_namespace,transpilation_namespace}.rs` restrict the terminal
  CLI's transpilation namespace to the roots queried by the remaining built-in rewrites
  (`Math`, `Object`, `Function` and `$jscomp`). They capture declarations before any of those
  rewrites. Debug builds and `CLOSURE_RS_GLOBAL_NAMESPACE_FAST=verify` check each lookup.
  Public and custom-pass compilations retain the full namespace.
- `jscomp/{build,build/bundled_script_summary,source_file/bundled_externs,check_side_effects,
  gather_getter_and_setter_properties}.rs` reuse statement indices and property spellings
  from bundled externs while the relevant syntax, names and annotations remain valid.
  `parsing/extern_snapshot.rs` exposes bundle-local string indices and `rhino/node/snapshot.rs`
  fills fixed-width arena columns in bulk.
- `jscomp/{gather_extern_properties,compiler,default_pass_config}.rs` share one ordered JS
  property set across optimizer passes, materializing the UTF-8 view only on demand.
  `jstype/property_map.rs` sorts large filtered lists by a prefix and resolves ties in
  full UTF-16 order.
- `rhino/jsdoc_info.rs` packs builder values directly, moves properties from consumed
  builders, and visits only set property bits when cloning. Suppression checks borrow
  their entries. `jscomp/ast_validator.rs` borrows strings and reports property violations
  directly in validation order.
- `parsing/parser/{parser,scanner,line_number_scanner}.rs` consume cached punctuation
  without cloning it, skip ASCII spacing directly and search for UTF-16 line endings
  in 16-unit blocks. The scanner caches repeated ASCII identifiers in files of at least
  4096 UTF-16 units. A hit requires the full spelling and never substitutes a keyword.
- `sourcemap/{util,source_map_generator_v3}.rs` scan blocks for escapable bytes, share one
  initialization check for slice bounds and batch Base64-VLQ segments between line breaks.
  Maps without embedded content skip the per-file content lookups and temporary lists.
- `jscomp/data_flow_analysis.rs` uses priority bits for AST graphs with up to 4095 nodes
  and unique priorities in `1..=node_count + 1`. Requeueing a node sets the same bit.
  For fewer than 64 nodes, the uniqueness check also builds the initial queue mask.
  Other priorities keep heap ordering and custom comparators keep the original queue.
- `jscomp/global_namespace.rs` looks up qualified roots with a borrowed UTF-16 prefix.
  `rhino/fast_hash.rs` accepts equivalent borrowed keys for set membership.
- `jscomp/remove_unused_code/parallel_leaf.rs` reuses worker-local block scopes, carries
  the token already read when queuing a child and skips subtrees without functions or
  relevant polyfill calls.
- `jscomp/reference_collector/{function_body,leaf_screen}.rs` reuses a boxed scratch
  buffer and maps dense name slots to free references in first-use order. Blocks are
  recorded when a retained reference first needs them.
- `jstype/js_type_registry/snapshot.rs` decodes the common one- and two-byte varints
  inline while restoring the typed extern snapshot.
- `jscomp/optimize_calls.rs` shares a traversal for ordinary, quoted-key and names-only
  reference collection. It descends into the final child in place when no postorder
  action remains and uses a single table lookup per interned key within each unit.
- `jscomp/node_util.rs` builds token membership tables at compile time for loop,
  control structure, statement and declaration predicates.
- `jscomp/parallel_parse.rs` checks the runnable thread count with one short read of
  `/proc/loadavg` when deciding how many workers to use.

- `jscomp/node_util.rs` checks `arguments` with interned string equality and skims for names and
  functions. It still stops at non-arrow functions.
- `jscomp/deps/js_file_regex_parser.rs` screens dependency keywords with a two-letter
  table before checking the full spelling. It shares the UTF-16 line scanner in
  `parsing/parser/line_number_scanner.rs` with only CR and LF enabled for BufferedReader.
- `jscomp/deps/module_names.rs` copies unescaped runs and canonicalizes borrowed UTF-8
  segments in one output buffer. It preserves the empty segments from Java's split.
- `jscomp/{compiler_input,prebuild_dependency_info}.rs` read cached flags and lists under
  the input lock and release it before parsing. Each immutable dependency snapshot
  shares its data across clones.
- `jscomp/deps/sorted_dependencies.rs` borrows inputs for the strong and weak dependency
  worklists. Ordering consumes each completed input's imports in insertion order.
- `jscomp/node_util.rs` builds the set of built-in constants once and tests
  borrowed names for membership.
- `jscomp/coding_convention.rs` rules out impossible assertion functions by
  the final property of the callee. It checks Closure primitives first and
  compares full names on possible matches, including synthetic dotted properties.
- `jscomp/modules/module_metadata_map.rs` caches each immutable path's module
  name so renaming can reuse it for every binding.
- `rhino/js_string.rs` joins names around a separator in a single UTF-16
  allocation during property renaming and type inference.
- `jscomp/make_declared_names_unique.rs` interns short generated names from a
  stack buffer. Long names keep a heap buffer. Both preserve all UTF-16 units.
- `jscomp/remove_cast_nodes_and_trailing_commas.rs`, `rhino/node.rs`
  (`Ast::clear_trailing_commas_below`): in an arena that never held a CAST node, the pass clears
  the trailing-comma flags with one scan of the property masks instead of traversing the externs
  and the sources (Java: always a traversal). Nodes outside both roots keep their flag, as there.
- `cli/java_charset_names.rs`: `--charset` accepts the names `Charset.forName` knows in the
  reference JDK. Names of charsets other than US-ASCII and UTF-8 are a sorted table, because they
  only decide between the warning for an unsupported charset and the error for an unknown one.
- `jstype/js_type_registry/extern_changes.rs`, `jstype/js_type_registry.rs` (`noted_types`,
  `noted_properties`), `jscomp/type_check.rs` (`BundledExternCheckState`): which statements of the
  bundled externs `TypeCheck` passes over. It finds nothing in the bundle alone, so a statement
  needs no check while the types that it looks at are as they were restored. From the restore to
  `TypeCheck`, `data_mut` and `property_mut` keep what a type or property of the externs was before
  its first change, and `extern_changes_take` compares. When the program did more than adding
  properties (another prototype, supertype, interface or property type, an extern declared again),
  every statement is checked. So is it when a type with a new property is a structural interface, or
  when a structural interface of the externs has a property of that name, since types that did not
  change may then match others; the types of `Window` and of the global `this` are exempt, because no check of an
  extern statement compares them with a structural interface (test
  `extern_types_compared_structurally`). Otherwise only the statements
  about types with new properties and their subtypes are checked, and those whose names do not have
  the types the externs give them (`has_bundled_types`): `Blob.prototype = null` or `/** @suppress
  {duplicate} */ var PointerEvent = MouseEvent` in a program changes the type of a name and no type.
  Properties that the compiler derives without the program do not count: `call`, `bind` and `apply`
  of a function type that was asked for them, and what `addMissingInterfaceProperties` declares.
  When the recorded resolution does not apply, `resolution_compare` resolves the types and compares
  what that changes with the record; if anything differs, every statement is checked. Golden cases
  `cli/tests/data/fuzz_regressions/extern-*`; `CLOSURE_RS_SKIP_EXTERN_TYPECHECK=off` checks
  everything.
- `jstype/js_type_registry/resolution.rs`, `jstype/js_type_resolver.rs` (`Closer::close_with`),
  `jstype/js_type_registry.rs` (`extern_watch`, `data_mut`, `property_mut`, `data_mut_memo`),
  `jscomp/typed_scope_creator/typed_externs.rs` (`close_type_resolver`), `typed_externs.bin`: what
  the types of the bundled externs resolve to is taken from the prepared data. Java's
  `JSTypeResolver.Closer#close` resolves every type in the order of creation; the restored types of
  the bundled externs come first, so their resolution reads only their own fields, the type names
  and the global vars they mention. A section of the data holds what it changes in the
  canonical compile: the changed fields, property types, the prototypes made for functions without
  one, the new types, and the names added to the two sets of properties of unions. It is applied
  while the resolver closes, before the rest of the queue, so the program's types keep the ids they
  have after an ordinary resolution. It applies only when the externs were restored and no restored
  type or property changed since (`ExternWatch`, noted by `data_mut` and `property_mut`; memos of
  pure computations use `data_mut_memo`; the global this type is exempt, because no recorded name
  leads through it and no extern union contains it), when the externs' own deferred stubs and
  function scopes changed the same types as in the canonical compile, and when the type names and
  vars that resolution looks up are the recorded ones. The generator refuses data when resolution
  reports anything, does not find a name or refers to a type of the program.
  `CLOSURE_RS_EXTERN_RESOLUTION=off` resolves as Java does, `=verify` does so and compares the
  changes with the data; `CLOSURE_RS_TYPED_EXTERNS_LOG` also logs `resolution applied` or the reason
  it did not apply. The section is made and checked with the rest of the data
  (`typed_externs_data_is_current`), and `typed_externs_resolution_leaves_the_ordinary_state`
  compares the registry after both ways.
- `jscomp/type_inference.rs` (`traverse_linear_extern_statements`, `resolve_cached_extern_proto`,
  `resolve_cached_extern_root`, `declared_qvar_type`), `jscomp/linked_flow_scope.rs`
  (`may_have_simple_overlay_linked`): the fast path of plain extern statements stays in use after an
  extern var got a flow type (it was left for good at the first one); a statement whose root or
  assigned name has a flow type takes the ordinary traversal. It also covers names with a var
  declared for the qualified name: the type of a declared var comes before the property's type
  (`TypeInference#getPropertyType`), an inferred one does not count, and `Foo.bar;` declares a
  missing property as `ensurePropertyDeclared` does. `CLOSURE_RS_COW_FLOW_SCOPE=off|verify` covers
  both; `extern_statements_infer_as_the_ordinary_traversal` (closure-cli) compares the modes.
- `jscomp/type_inference.rs` `has_inherited_property`: `addMissingInterfaceProperties` looks for a
  property directly on the types of the prototype chain, where `hasProperty` would find it, and
  calls `hasProperty` only when it is not there.
- `jscomp/build/bundled_script_nodes.rs`, `source_file/bundled_script.rs` (`NodeTable`),
  `source_file/bundled_externs.rs` (`ScriptNames`), `rhino/node/snapshot_watch.rs`
  (`Ast::parsed_script_nodes`): `build.rs` records for each bundled extern script the positions, in
  its parse, of its global declarations, its references by name and its parameters, when it has only
  the shapes `bundled_script_nodes.rs` lists (all but `es3.js`, which declares `arguments`,
  `asynccontext.js` and `whatwg_encoding.js`). While the parsed nodes are unchanged (`SnapshotUse`),
  the global scope takes its declarations from the table; Normalize marks the names that are
  constant by convention and renames the parameters (each is declared once, by its own function, and
  nothing refers to it); InlineObjectLiterals, the scan for extern variable names and
  DeclaredGlobalExternsOnWindow read the names from it. Java walks the externs in each of these
  passes. The numbered names Normalize gives the parameters (`x$jscomp$1`, ...) are precomputed as
  well; the number comes from the same counter as in Java. Normalize reports the renamed parameters
  as a change of the script, not of each function. A test compares every table with a walk of its
  script, and others compare whole compilations (tree, output, diagnostics) with ones whose externs
  are ordinary files with the same text, for code that redeclares, assigns, extends or names extern
  variables and parameters and for several options. `CLOSURE_RS_EXTERN_NODE_TABLES=off` walks the
  scripts. The tables are made by every build, so there is no file to regenerate.
- `jscomp/declared_global_externs_on_window.rs`, `rhino/node/snapshot_watch.rs`
  (`Ast::watch_generated_statements`): the statements this pass appends to a bundled script
  (`window.X;`, `window.X = X;`, `window.X = Y.Z;`) are registered and their edits tracked like
  those of the parsed ones. The passes that leave out the parsed statements of an unchanged script
  (VarCheck, VariableReferenceCheck, ConstCheck, StrictModeCheck, RewriteGoogJsImports, the getter
  and setter collection, scope creation, Normalize, CheckSideEffects) leave these out as well: they
  declare nothing, assign no variable and name only `window` and globals the script uses. Before,
  every later pass walked them.
- `jscomp/ast_validator.rs`: the parsed and the generated statements of an unchanged bundled extern
  script are not validated: a test validates the parsed ones of all scripts, and without the
  validation of types, of SCRIPT feature sets and of required inlinings their validity depends only
  on what the snapshot watch tracks (tokens, children, strings) and on the validated properties,
  which one scan of the property masks shows to be absent. Required inlinings are not looked for
  when no JSDoc of the arena ever had `@requireInlining`.
  `CLOSURE_RS_AST_VALIDATOR_EXTERNS=off|verify`.
- `jscomp/remove_unnecessary_synthetic_externs.rs`: the pass returns at once when no node of the
  arena has the property VarCheck gives the declarations it makes up (Java scans all globals).
- `jscomp/make_declared_names_unique.rs`, `normalize.rs` (`is_numbered_name`): the renamers skip the
  lookups of generated names while no reserved or declared name has the form
  `<name>$jscomp$<digits>` that a generated name has. When such a name appears, the generated names
  so far are added to the map and the lookups are done. Before, any name with `$jscomp$` in it, such
  as those of a transpilation runtime library or a polyfill, ended the shortcut.
- `jscomp/optimize_calls/bundled_references.rs`, `optimize_calls.rs`
  (`ReferenceMap::lacks_unused_externs`), `pure_function_identifier.rs`: Java's
  PureFunctionIdentifier collects every reference in the externs. It ignores those that read a value
  and looks up only the names that the program calls and the names such a definition has as its
  value. The build records the definitions of each name and property in the bundled externs (one
  hash table over all scripts); only those of the names that the program or an extern file without a
  table mentions are added to the map, with the names they are defined as in turn. When the pass
  finds artificially pure functions that it may have to report, all references are collected again,
  because the reports follow the order of the map. Other passes that use the reference map get all
  references. `CLOSURE_RS_PFI_EXTERNS=off|verify`.
- `rhino/node/skim.rs`, `jscomp/focused_traversal.rs`, `jscomp/node_traversal.rs`
  (`Callback::mark_paths`), `jscomp/unique_id_supplier.rs`: many passes traverse every node of the
  program to act on a few. Java visits all of them. `NodeId::skim_subtree` and `skim_visits` walk
  only the dense tree links and give the nodes with one of a few tokens, `skim_visits` in the order
  of a `NodeTraversal`'s visits. A pass that implements `FocusedCallback` marks the paths from the
  script to the nodes where `shouldTraverse`, `visit` or a scope hook does anything or can fail
  (`PathMarks`, a bit per node), and the ordinary `NodeTraversal` enters only marked nodes. Order,
  scopes and change scopes are those of the full traversal, and nodes made during the traversal
  count as marked. Where skipped nodes would have taken unique ids, `skip_unique_ids` takes them.
  Used by `RewriteAsyncFunctions`, `RewriteAsyncIteration`, `Es7RewriteExponentialOperator`,
  `RewriteObjectSpread`, `Es6NormalizeClasses`, `SubstituteEs6Syntax`, `FindModuleDependencies`,
  `FindMutableExports`, `RenameGlobalVars`, `AliasesInliner` and
  `RewriteSimpleDestructuringAliases`. `CombinedChecks` does the same when every check in it
  implements `mark_paths` (`CheckSuspiciousCode`, `CheckDuplicateCase`, `CheckGlobalThis`,
  `CheckUnreachableCode`, `CheckMissingReturn`); with any other check it traverses everything.
  `CLOSURE_RS_FOCUSED_TRAVERSAL=off` traverses everything; `=verify` also panics when a callback
  changes the tree, reports something or changes its `results()` at an unmarked node. When a focused
  pass starts to act on another kind of node, extend its marks.
- `jscomp/remove_property_renaming_calls.rs`, `jscomp/process_closure_primitives.rs`,
  `jscomp/check_side_effects.rs` (`StripProtection`), `jscomp/peephole_transpilations_pass.rs`,
  `jscomp/collapse_variable_declarations.rs`, `jscomp/denormalize.rs`,
  `jscomp/convert_to_dotted_properties.rs`: find the nodes they act on with `skim_visits` instead of
  a walk of their own.
- `jscomp/strict_mode_check.rs`: the workers of `traverse_leading` also check inputs too small for
  two threads, on the compiler thread, instead of the `Shared` traversal
  (`CLOSURE_RS_CHECKS_PARALLEL=off|verify`).
- `jscomp/normalize.rs`: the scope-free walker of pass 2 declares the names in destructuring
  patterns, default values and rest parameters itself. Scripts with `with`, `eval`, imports,
  exports, module bodies or `arguments` in a pattern still take the traversal
  (`CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=off|verify`).
- `jscomp/polyfill_usage_finder.rs`, `jscomp/global_namespace.rs`: the polyfill scan and the
  watched-roots filter first mark the paths to the names they look for and enter nothing else. The
  polyfill scan also enters `RETURN`, `THROW` and `BLOCK` branches, which can pass on guards. The
  filter enters everything when it also collects unfiltered extras or module boundaries, and below
  nesting depth 512 (`CLOSURE_RS_POLYFILL_FAST=off|verify`,
  `CLOSURE_RS_GLOBAL_NAMESPACE_FAST=off|verify`).
- `jscomp/gather_getter_and_setter_properties.rs`: passes over subtrees whose recorded token groups
  (`SubtreeTokens::is_known`) contain nothing to gather.
- `jscomp/ast_validator.rs`, `rhino/node.rs` (`NodeId::is_plainly_valid`): names, property accesses,
  strings, `this`, `true`, `false` and `null` with the right children and string and no validated
  property are accepted with one check. Only when neither types nor required inlinings are
  validated.
- `rhino/java_lang.rs` (`string_compare_to`), `jscomp/lightweight_message_formatter.rs`: `compareTo`
  tells equal strings at once and skips the common prefix in 8-byte steps; a message is written into
  one UTF-8 string. `rhino/node.rs`: `getJSType` is inlined and its failure is a cold function.
- `crates/rhino/src/jscomp_colors/{color,color_registry}.rs`,
  `crates/rhino/src/node/range_conversion.rs`, `crates/jstype/src/property_map.rs`,
  `crates/jscomp/build/runtime_libraries.rs`,
  `crates/jscomp/src/serialization/{color_pool,js_type_reconserializer,convert_types_to_colors,runtime_libraries}.rs`,
  `crates/jscomp/src/{type_check,infer_js_doc_info,check_access_controls}.rs`,
  `crates/jscomp/src/typed_scope_creator/typed_externs.rs`: less work on the types of unchanged
  bundled externs after inference. A color no longer holds the ordered set of its own property
  names: it remembers which types it was made of (`OwnPropertySource`) and collects the names when
  property disambiguation, a serializer or a comparison asks. The registry keeps the supertype edges
  in one table (`SupertypeGraph`), and `build.rs` makes the color ids of the runtime library's types
  and their index (test `prepared_color_ids_are_those_of_the_types`)
  (`CLOSURE_RS_DIRECT_COLOR_POOL=off|verify`). `RemoveTypesAndApplyColors` converts the nodes of a
  bundled script that nothing changed since it was loaded by arena position, without walking its
  tree (`CLOSURE_RS_FAST_TYPES_TO_COLORS=off|verify`). When the typed externs were restored from
  `typed_externs.bin`, `TypeCheck` also skips, for types that nothing outside the bundle changed
  (next item), the interface checks of classes declared by function expressions and the `window.X =
  X;` statements `DeclaredGlobalExternsOnWindow` appends, which the restore has compared with the
  recorded ones. A bare property statement (`window.opera;`, `Foo.prototype.bar;`) is passed over
  only when the type of the property node itself is one of the bundled externs' types, too
  (`ExternTypes::contains`): a property without a type in the externs can have one of the program
  while no type of the externs changed (cases `extern-property-type-in-a-function`,
  `extern-name-is-a-closure-namespace`). `InferJSDocInfo` trusts the statement records of unchanged
  scripts (`CLOSURE_RS_SKIP_EXTERN_TYPECHECK=off|verify` for both; test
  `changed_interfaces_of_bundled_classes_are_checked`). `CheckAccessControls` checks the receiver of
  consecutive extern declarations once and gives the appended statements the short path of the other
  declarations; a property name with a visibility annotation, or an assigned one with a constant
  annotation, takes the ordinary path (`CLOSURE_RS_FAST_ACCESS_CONTROLS=off|verify`).
- `rhino/node/snapshot.rs` (`FastBundle`), `rhino/rhino_string_pool.rs` (`pack_unique`,
  `intern_unique_packed`), `rhino/js_string.rs`: the merged snapshot of the bundled externs
  (`CRSBEX03`) holds a script's nodes in columns (links, positions, property profiles, strings,
  tokens), and each column of the arena is filled by one loop over a slice of exact length; the few
  nodes with other kinds, original names or property lists are listed with their index and set
  afterwards. A JSDoc, type expression or property list that has one reference is written at that
  reference and built in place; only shared ones go through a table. The script that introduces the
  implicit template bound appends its nodes before it decodes its properties, as before. The string
  table is ordered by pool shard, with the pool keys computed by `build.rs` (the same
  `JsString::key_of_units`), and is interned with one lock per shard and one block for all code
  units. `build.rs` writes the file on every build; `CLOSURE_RS_FAST_EXTERN_LOAD=off|verify` and the
  test `fast_bundle_matches_legacy_snapshots_across_all_bundled_externs` compare it with the
  per-file snapshots.
- `rhino/{jsdoc_info,js_type_expression,node}.rs`: `JSDocInfo` boxes its rare maps and sets (48
  bytes), `JSTypeExpression` has a shared source name of one word (16 bytes), and `PropListItem` is
  aligned to 16 bytes. With the reference counts they are 32 or 64 bytes: mimalloc v3's aligned
  allocation (which Rust's `GlobalAlloc` uses) serves powers of two directly and over-allocates
  through a slower path for other sizes.
- `parsing/{parser_runner,config}.rs`, `jscomp/compiler_options.rs`, `rhino/java_lang/pattern.rs`,
  `jscomp/polyfill_usage_finder.rs`: parser configurations without extra annotation names share
  their name sets (cheap to compare with the configuration of the extern snapshots, once per file);
  `Pattern::compile_on_use` compiles the default conformance path pattern when it is first matched;
  `Polyfills.fromTable` removes `.*\.prototype\.` without the regular expression unless the symbol
  has a line terminator.
- `jscomp/deps/js_file_regex_parser/module_lines.rs`, `jscomp/deps/js_file_regex_parser.rs`,
  `jscomp/deps/js_file_line_parser/lines.rs`: outside shortcut mode the dependency scan finds the
  lines that begin with `import` or `export` once comments are stripped with bit masks over blocks
  of 64 UTF-16 units, and parses only those (Java: strips and matches every line). A text that may
  contain `goog.` after stripping and joining its lines, or that contains `@externs`, `@nocompile`
  or `@provideGoog`, takes the loop over all lines (`CLOSURE_RS_FAST_DEP_SCAN=off|verify`).
- `cli/java_io.rs`, `jscomp/compiler.rs` (`CodeBuilder::append`, `HeldCode::new`),
  `jscomp/compiler_license_tracker.rs`, `sourcemap/util.rs`: printed code is counted, narrowed and
  encoded in blocks, with runs of ASCII apart from other characters. The license trackers compare
  the source file object of a node with the last one before they compare names. Escaping a string of
  fewer than 64 units uses a 512-byte buffer instead of clearing 16 KB.
- `jscomp/deps/node_module_resolver.rs`: keeps what `internalResolveJsModule` found, by script and
  module address (Java resolves each import again in the dependency scan, the module map and the
  module rewriting). The result depends only on the addresses and on fields that never change;
  addresses that are not found are looked up each time. A debug assertion compares.
- `jscomp/deps/module_names.rs` makes a JS identifier in one pass over the bytes instead of Java's
  chained replacements. `jscomp/js_chunk_graph.rs` and `jscomp/compiler.rs` remove inputs from their
  working sets with `swap_remove`, as the order of those sets is never looked at.
- `jscomp/modules/es_module_processor.rs` (`may_have_mutable_local_export`): the pre-scan for
  exports that a function or static block may assign reads the NAME nodes only and climbs to the
  hoist scope from those that are exports (`CLOSURE_RS_FAST_MUTABLE_EXPORTS=off|verify`). It looks
  below names too: an assignment in the initial value of another variable makes an export mutable.
- `jscomp/reference_collector/function_body.rs`: `VariableReferenceCheck` analyses functions without
  scope objects for every input, on the compiler thread if there is not enough code for several
  (before: only from a million characters and with two threads or more). Bodies that delegate to
  nested functions are still prepared in parallel for large inputs only. A function with a `let` or
  `const` of a `for`-`in` or `for`-`of` that the head of the loop also reads is left to the
  traversal. The default values of a function without a block are looked up in the function block
  that ended before it, as in Java, whichever way that was analysed
  (`CLOSURE_RS_VRC_PARALLEL_LEAF=off|verify`).
- `jscomp/strict_mode_check.rs` (`ScriptWorker::is_quiet`, `WorkerScopeFrame`): the worker of the
  leading checks calls them only at nodes where one of them may do something: nodes with JSDoc, with
  a token or a name (told by its length) that a check looks for, or whose parent may ignore their
  value. A check added to the worker must add its tokens to `LOOKED_FOR`; builds with debug
  assertions run the checks at every skipped node and assert that they note nothing. A scope with
  more than 32 names finds them in a set, and scopes are searched from the outermost, so that inner
  ones are filled only for names that no outer one has (`CLOSURE_RS_CHECKS_PARALLEL=off|verify`).
- `jscomp/syntactic_scope_cache.rs` (`recorded_unchanged_since`), `peephole_optimizations_pass.rs`
  (`FixpointRun::holds_with_mark`, `PrescreenCtx::existing_valid_stmt`),
  `peephole_remove_dead_code.rs`: the marks of `PeepholeFixpoint` and the kept side effects of
  statements and commas are valid while a node is unchanged since the `change_clock` they were made
  at. They were compared with `cached_subtree_stamp_with_flags`, whose flag stamps have `flag_epoch`
  in their high half, while the flag round of a clock has not: the epoch is at least 1 after the
  first drain, so that no mark held once the flags of any node had changed, and later rounds and
  runs walked nearly every statement again. All of them now ask `recorded_unchanged_since`, which
  compares the resets (a new epoch is one), the structural round and the flag round, or no flag
  round when no flag has changed since. (`CLOSURE_RS_PEEPHOLE_FIXPOINT=verify` checks what is
  skipped, as before.)
- `jscomp/peephole_optimizations_pass.rs` (`listed_tokens`, `PeepWalker::visit_listed`): Java
  traverses every node in `postNormalizePeephole`, whose optimizations act on statement lists
  (`ExploitAssigns`), LET and CONST (`OptimizeLetAndConstPeephole`) alone. A pass of no other
  optimization collects the nodes with these tokens, a script (`NodeId::skim_visits`) or a change
  scope (`list_nodes_of_scope`) at a time, in the order of the traversal, and visits them. The
  visits do not change which nodes these are: `ExploitAssigns` moves an expression statement into a
  later statement of the list it visits, whose nodes were all visited before the list, and the other
  only changes the token of the node it visits. The first traversal needs a ROOT of scripts; any
  other root is traversed. `CLOSURE_RS_PEEPHOLE_LISTED=off` traverses every node; `=verify` lists
  the nodes again after the visits and checks that there is no new one.
- `jscomp/flow_sensitive_inline_variables.rs` (`CandidateScreen`): Java builds the graph of every
  function with an assignment and analyzes it twice. For the functions whose analysis for uses may
  be left out anyway (`InlineAnalysis::DeferUses`) one walk first looks for a variable that could be
  inlined: one with a declaration with a value or an assignment statement whose value has no node
  `is_rhs_safe_to_inline` forbids and no side effects, and with a read outside of loops. A variable
  is out again when it surely has two uses: nothing else writes it, two reads lie in later
  statements of the statement list its definition is in, and `needs_no_graph` holds, so that a
  statement of a list is entered from the one before it only and the definition reaches both reads.
  Reads that `computeMayUse` passes over do not count: those in the second or a later variable
  declared in the head of a `for`, and in what a `for`-`in` or `for`-`of` assigns to, unless that is
  a pattern. A statement the walk does not know, a second write, a definition that is not in a BLOCK
  and types without colors leave the function to the analysis. `CLOSURE_RS_FSIV_SCREEN=off` analyzes
  every function; `CLOSURE_RS_FSIV_PARALLEL=verify` runs the serial analysis on those ruled out as
  well and checks that it inlines nothing.
- `jscomp/structured_liveness.rs` (`visit_live_variables`), `dead_assignments_elimination.rs`: Java
  builds a control flow graph of every function `DeadAssignmentsElimination` looks at and iterates
  `LiveVariablesAnalysis` over it until nothing changes, nearly always to find every assigned
  variable live. In a function of expression statements, declarations, `if`, loops, unlabeled jumps,
  `return` and `throw` the edges follow from the nesting of the statements. One walk lists what each
  graph node reads and writes; one pass over the list from its end, two over the body of a loop,
  finds what is live after each node (each node takes away and adds fixed sets, so a second round of
  a loop finds the least fixed point the iteration ends with). A `throw` that no edge leads to is no
  node of the graph and is left out; other statements are nodes whether they are reached or not.
  `may_have_dead_assignment` asks this with reads that are surely in the `gen` set and writes that
  may be in `kill`; only when some assignment may be dead, or for `a = a`, are the scopes, the graph
  and the liveness computed as before. `switch`, `try`, labels, `with`, synthetic blocks, a jump
  outside of a loop, nested functions and classes, a function as a node in the head of a loop,
  logical assignments, parameters with patterns or defaults, `arguments` and more than 128 names
  give up. `CLOSURE_RS_DAE_STRUCTURED=off` never asks; `CLOSURE_RS_DAE_PARALLEL=verify` checks that
  the serial pass removes nothing from the functions left out.
- `jscomp/make_declared_names_unique.rs` (`name_root`): `ContextualRenameInverter` remembers for a
  variable to be renamed every variable its new name could shadow or be shadowed by, only to compare
  their names with the new one. The new name is the part of the old one before its last `$jscomp$`,
  or that with a `$jscomp$` and a number behind it, so that all of these are the same up to the
  first `$jscomp` not at the start. The workers of the fast path compare a hash of this part and
  leave out variables that have another one. `CLOSURE_RS_INVERT_RENAME_FAST=off` keeps all;
  `=verify` compares the renames with those of the serial traversal.
- `jscomp/coalesce_variable_names.rs` (`run_structured_coloring`), `live_variables_analysis.rs`
  (`NodeGenKill`): `CoalesceVariableNames` marks the conflicts of its variables from the live
  variables before and after each graph node. For functions `visit_live_variables` (above) knows the
  edges of, they come from there, with the `gen` and `kill` sets of `compute_gen_kill_u128` for the
  same nodes, so that the sets are the same as those of the graph. The nodes it does not visit
  (`BLOCK`, `EMPTY`, `debugger`, `break`, `continue`) name no variable, and what is live around them
  is live before the node that follows. A function in which `arguments` lets parameters escape needs
  its graph. `CLOSURE_RS_COALESCE_STRUCTURED=off` builds every graph; `=verify` also builds it,
  compares the colors and aborts the process at a difference.
- `jscomp/disambiguate/{color_find_property_references,disambiguate_properties}.rs`,
  `rhino/node/skim.rs` (`skim_postorder`), `rhino/jscomp_colors/color.rs`
  (`Color::visit_own_properties`): the two walks for property references read only the tree links of
  the other nodes, and the graph node of an extern receiver is found by its color's slot. The own
  properties of a color are visited without collecting them into a set (Java: a set per color). A
  property that nothing renames gets an entry only where a node of the graph that is built has it:
  only there can it change the order in which types are visited, which picks the representatives of
  the clusters and so the names (`CLOSURE_RS_FAST_DISAMBIGUATE=off|verify`).
- `jscomp/serialization/convert_types_to_colors.rs` (`RemoveTypes::convert_loaded_nodes`),
  `rhino/node/range_conversion.rs` (`DocConversion`): without type checking, too, the JSDoc of a
  bundled script whose tree is the loaded one is simplified by the slots of its nodes (Java: a walk
  over all externs); statements added since are walked. Nodes whose JSDoc keeps the same tags share
  one property list, with and without types (`CLOSURE_RS_FAST_TYPES_TO_COLORS=off|verify`).
- `jscomp/serialization/{convert_types_to_colors,serialize_types_to_pointers}.rs`
  (`gather_and_convert`, `lower_gathered`), `rhino/node/range_conversion.rs`
  (`replace_jstypes_in_postorder`, `PendingColors`): one walk gathers the types and property names
  of the tree and stores the slots of the colors to come; the table of colors is filled when they
  are known (Java: one walk to gather and one to convert). Nothing reads the types of nodes in
  between. Trees with type summaries or closure-unaware code, whose parts the two walks do not both
  visit, take the two walks (`CLOSURE_RS_ONE_COLOR_WALK=off|verify`).
- `rhino/node/property_declaration.rs` (`Ast::new_property_declaration`),
  `jscomp/declared_global_externs_on_window.rs`: the statements `window.x;` and `window.x = x;` for
  the global names of the externs are appended to the columns of the arena at once, with the node
  order, positions, original names and recorded changes that `IR` and `srcref_tree` give. Names that
  are not as parsers make them, type aliases and externs without `var window` are built node by node
  as before. A new column of `Ast` has to be added here as well.
- `jscomp/inline_properties.rs` (`GatherCandidates::walk_unit`, `UnitPlace`): a top-level statement
  whose log is not kept is walked over the tree links for the tokens `visit` acts on, in the order
  of the traversal's visits (Java: a `NodeTraversal`, which tracks the scopes of every node).
  Whether an assigned GETPROP is in the global hoist scope, and the function around it, are read
  from the nodes between it and the statement. When the traversal may contain synthetic blocks, or
  without the cache, the statement is traversed. `CLOSURE_RS_INLINE_PROPERTIES_CACHE=verify`
  traverses and compares the log of this walk as well.
-
  `jscomp/{dead_property_assignment_elimination,function_argument_injector,function_injector,inline_functions,inline_simple_methods,node_util}.rs`:
  the walks of a function that look for `arguments`, `eval`, inner functions, modified parameters or
  property writes, and the signature walk of InlineSimpleMethods, read only the tree links of the
  nodes they do not act on (`rhino/node/skim.rs`), in the order of Java's recursion.
  `closure_coding_convention.rs` (`is_property_rename_function`) compares the length of the name
  before the qualified name. The fast path of DeadPropertyAssignmentElimination lists a function
  before the functions in its parameter list, as Java enters them.
- `jstype/js_type_registry/resolution.rs` (`note_watched_addition`, `resolves_alone`,
  `additions_are_harmless`), `jstype/property_map.rs` `put_prototype_string`,
  `jstype/templatized_type.rs`, `jscomp/typed_scope_creator/typed_externs.rs`: the recorded
  resolution of the bundled externs' types also applies when the program or an extern file of the
  user gives an instance of an extern class a new property (a declared global is one of `window`'s
  type). Java resolves the property's type while it resolves that instance type, before the other
  types of the program; here it is resolved later, in its place in the queue. That is the same when
  the type resolves to itself without looking up a name, making a type or reaching an extern type
  that is not resolved yet: primitives, native types, and functions, classes and prototypes of the
  program made of those, without interfaces. The owner must be an instance of a named constructor
  and not the type of the global `this`, whose properties equality and hash codes do not look at,
  and no extern property, deferred extern declaration or part of a type name may have the property's
  name. Anything else takes the ordinary path. The state of a templatized type's replacer, which
  looking up a property changes and nothing reads, is a memo of the data and no longer a change of
  the type. `CLOSURE_RS_EXTERN_RESOLUTION=off|verify`. The data is regenerated as described for
  `typed_externs.bin`.
- `jscomp/node_traversal.rs` (`Callback::passes_over`, `traverse_below_passed`),
  `jscomp/type_inference_pass.rs` `FirstScopeBuildingCallback`, `jscomp/typed_scope_creator.rs`
  `AbstractScopeBuilder` and `FirstOrderFunctionAnalyzer`: a callback can say by a node's token and
  its parent's that `shouldTraverse` returns true without an effect and `visit` does nothing; the
  traversal then goes on with the node's children (Java: calls both at every node). Only tokens
  without a handler that never create a scope are passed over, and only below a node that creates no
  block scope. The first walk acts on entering scopes only; the scope builder does nothing at names,
  properties and operators other than a property or element access that is a statement of its own;
  the analyzer looks at statements, returns and assigned names, so names and properties are passed
  over only below tokens that never assign to a child (`NEVER_ASSIGNS_CHILD`). Deferred actions
  belong to statements, which are never passed over. `CLOSURE_RS_PASS_OVER=off` calls back at every
  node; a unit test compares the types, scopes and warnings of both walks.
- `crates/memory` (`src/memory.c`): `memcpy`, `memmove`, `memset`, `memcmp` and `bcmp` of the static
  Linux x64 binary. Those of musl for x86-64 are small, not fast (`rep movsq` for every copy, a
  comparison byte by byte) and took 6% of the time. The crate is C because Rust code would need
  `unsafe`, and because the C compiler is needed for mimalloc and zlib anyway; nothing in Rust calls
  it. `tests/memory_functions.rs` compares them with byte loops through safe slice methods, and
  `release.yml` runs it on the musl target and checks that the binary contains them. Other targets
  use the functions of their system.
- `.cargo/config.toml` `[env] CFLAGS`: options of mimalloc's C code. `MI_ENABLE_LARGE_PAGES=0`:
  blocks of more than 64 KiB are allocated one after the other instead of in a 4 MiB page per size
  class, so they share huge pages (18 to 30 MB less peak memory in the measured benchmark jobs, and
  less zeroing in the kernel). `MI_SKIP_COLLECT_ON_EXIT=1`: the heap is not collected when the
  process ends. A `CFLAGS` in the environment replaces them; the output is the same either way.
  (MSVC builds compile mimalloc as C++ and ignore `CFLAGS`.)
- `jscomp/parallel_parse.rs` (`parallel_thread_count_for_long_pass`): Java runs every pass on one
  thread. The read-only analyses that take longest for their input (normalize pass 1, the inversion
  of unique names, coalescing, flow-sensitive inlining, dead property assignments, the
  remove-unused-code prefill, the variable check, variable renaming, the peephole prescreen, the
  polyfill scan, the const check and the shared checks traversal) get one worker thread from 500K
  UTF-16 units of source (`LONG_PASS_MIN_CHARS`), where each saves about a millisecond or more;
  starting a thread costs 0.1 to 0.3 ms and the memory of a new allocator heap. A third thread waits
  for 1.5M units; the other analyses keep their limits. The number of threads never changes a
  result: what the workers find is merged in source order. `CLOSURE_RS_PARALLEL=off` starts none;
  `=force` starts them on a busy machine too, so that a check of the parallel paths does not
  silently test the serial ones.
- `jscomp/strict_mode_check.rs` (`run_parallel_leading`): the shared checks traversal (Java's
  checkJsDocAndEs6Modules, script after script) splits a script of at least twice a worker's run
  (total length / (5 x threads), at least 20,000 units). The compiler thread walks it first and
  leaves runs of sibling statements as `DeferredStatements` with all the state the walk has there:
  the populated scopes, the root of the hoist scope, the node of the `super` context and the module
  imports. Only children of a SCRIPT, MODULE_BODY or BLOCK are left, and only where the `super`
  context is `SuperNotAllowed`, which records nothing. Everything else a worker holds is only
  written, and is merged at the position of the statements, so the diagnostics are in the order of
  the serial walk. `CLOSURE_RS_CHECKS_PARALLEL=off|verify` (`verify` makes runs of 200 units and
  compares every diagnostic with the serial traversal).
- `jscomp/inline_variables.rs` (`InlineVarsCleanCache::clean_locals_only_global_fns`,
  `kept_hoisted_hits`), `jscomp/reference_collector.rs`
  (`try_skip_global_function_if_no_pending_hoist`, `hoisted_name_hits`),
  `jscomp/reference_collector/function_body.rs` (`for_each_spelling`): Java's InlineVariables in
  LOCALS_ONLY mode traverses every function of the global scope on every run. The port skips an
  unchanged clean one unless something in it names a hoisted function that is still to be collected,
  since the traversal would jump to that function there. The names of hoisted functions in a
  function are now kept with it instead of being looked for on every run. They hold while its
  full-subtree change stamp is the same and the hoisted names are among those they were looked for
  with (a new name starts a new round). When there is no kept answer, the free references of the
  function's clean entry list them, else a walk that takes the spellings of a block from its kept
  sites and enters only the nodes these delegate. The names are still resolved from the scope around
  the function on every run, so the decision is the same. `CLOSURE_RS_HOISTED_HITS=off` walks every
  time, `=verify` compares the kept names with a new walk.
- `jscomp/reference_collector/tree_screen.rs`, `leaf_screen.rs`, `clean_subtree.rs`,
  `function_body.rs` (`PrecomputePlan::LeafScreen`), `jscomp/inline_variables.rs`
  (`may_move_to_read`), `jscomp/node_iterators.rs` (`LocalVarMotion`): Java traverses every function
  on every run of InlineVariables. The port finds functions clean without a traversal, now also
  those that hold functions. Functions are screened bottom-up, each as soon as the functions in it
  are done, on helper threads for a program of a million characters or more and on the compiler
  thread otherwise. A function whose nested functions are all clean gets its references from the
  sites of its body and the free references of the nested functions, put together in the order of
  the traversal: children before a declared name, a function declaration's name before its body, and
  at the first reference to a hoisted function the jump to it, below the block of the body. If
  InlineVariables refuses each of its variables for these references alone, its scope exits change
  nothing, and the free references left over are those its traversal would add to the scopes around
  it. The refusals are those of `StandardVarExpert`; the `this` of the function is refused when a
  nested function reads the variable (`isThisRebound`), a value read once when `canMoveModerately`
  says so (the function then depends on the side-effect flags in it, as after a traversal), and an
  alias of a variable of the whole function when it is assigned twice. A class, a catch clause,
  destructuring, a default value with a name, a named function expression, a function declared in a
  block, a block variable named outside its block, or a nested function that is not clean leaves the
  function to the traversal. A result is used only while the function's full-subtree change stamp is
  the same and the names that resolved to nothing still do. Later runs screen the changed functions
  and those around them. A kept function with a jump inside also marks the functions around it,
  whose references are then not taken as being in statement order. `CLOSURE_RS_CLEAN_TREES=off`
  screens leaf functions alone, `CLOSURE_RS_CLEAN_SEEDS=off` screens nothing, and
  `CLOSURE_RS_CLEAN_SUBTREES=verify` traverses every screened function and compares its free
  references.
- `jscomp/syntactic_scope_cache.rs` (`drain_changes_coarsely`, `coarse_round`, `stamp_of`,
  `declaration_stamp_of`), `rhino/node/snapshot_watch.rs` (`Ast::sealed_snapshots`,
  `watched_nodes_end`, `generated_nodes`), `normalize.rs`, `rename_vars.rs`: `record_changes`
  follows every changed node up the tree to stamp its ancestors. After the first traversal of
  `Normalize` and around `RenameVars` most local variables have new names, up to 842K changes in one
  drain, and hardly a function is without one. At these three places a drain with at least 64
  changes, and at least one for every 16 nodes that are not of the bundled externs, is a coarse
  round: every node behind the last watched snapshot counts as changed in it (`coarse_round`, which
  the readers of the structural stamps take the maximum with), without a walk. The stamps only ever
  say that nothing changed, so a node in excess costs reuse and nothing else. No node may be missed:
  a change in a watched snapshot or in the statements generated for it is followed up the tree as
  ever, and any other changed node counts as changed itself, as do its ancestors unless one is a
  node of a snapshot. `Ast::sealed_snapshots` gives the snapshots no other node can be below (no
  change of structure, nothing appended but the unchanged generated statements); the nodes of all
  other snapshots, and those between the snapshots, are stamped. `nodes_changed_since` and
  `take_changed_functions` answer None across a coarse round, which their callers take as
  "everything". Java has no such cache; the output does not depend on it.
  `CLOSURE_RS_COARSE_CHANGE_ROUNDS=off` follows every change; `=verify` follows them after the round
  and aborts the process when a stamp is missing.
- `jscomp/typed_scope_creator/extern_inference.rs`, `jstype/js_type_registry/extern_inference.rs`,
  `jscomp/{type_inference_pass,type_inference,control_flow_analysis,linked_flow_scope,typed_scope}.rs`,
  `typed_externs.bin`: what `TypeInference` finds in the bundled externs is taken from the prepared
  data. Java infers the types of their statements in every compile. The bundled scripts come first
  in the control flow graph of the global scope, and their statements run once, in order, so what
  they change depends only on the externs' own nodes, types and vars and on the names they look up.
  A section of the data holds these changes in the canonical compile: the types of the nodes, the
  properties the statements declare (`window.X = X;`, and those `addMissingInterfaceProperties`
  adds), the flow types of inferred vars, and the types found not to be unknown (a memo). They are
  made when the flow reaches the first bundled script, and the graph has no statements for these
  scripts. They apply only when the externs were restored and resolved from the data, every var of
  the externs is still declared (`VarWatch`) and has the recorded type, the program has given
  properties only to the type of the global `this`, which no statement of the externs reads, or to
  instances of named classes with names that no statement looks up, the program declares no var with
  a qualified name that a statement looks up, and no global type with such a name, no type name of
  the externs got another type, and no Closure namespace starts with the name of a var of the
  externs. The data lists every qualified name of the statements, also those that have a var in the
  canonical compile: a statement without JSDoc (`opera.postError;`) declares its name at the end of
  the global scope and only when nobody did before, so the check leaves out only the vars whose name
  node is in the bundled externs. The types and namespaces matter because
  `TypeInference#getPropertyType` asks the registry for the qualified name of a property of unknown
  type; a `@constructor` or `@typedef` inside a function, or a `goog.module`, gives such a name a
  type without a new global var and without a change of an extern type
  (`JSTypeRegistry::type_names_after_externs`, `closure_namespace_names`; cases
  `cli/tests/data/fuzz_regressions/extern-stub-declared-by-*`, `extern-name-is-a-*`). The generator
  refuses data when a statement has a token it does not know, reads an undeclared name or the type
  of the global `this`, or changes anything else in the registry. `CLOSURE_RS_EXTERN_INFERENCE=off`
  infers as Java does, `=verify` does so and compares the changes with the data;
  `CLOSURE_RS_TYPED_EXTERNS_LOG` also logs `inference applied` or the reason it did not apply. The
  section is made and checked with the rest of the data (`typed_externs_data_is_current`), and
  `typed_externs_inference_leaves_the_ordinary_state` compares the registry, the vars, the node
  types and the output after both ways.
- `jscomp/typed_scope_creator/extern_checks.rs`, `jstype/js_type_registry/extern_checks.rs`,
  `jscomp/{type_check,infer_js_doc_info,check_access_controls}.rs`, `typed_externs.bin`: what
  `TypeCheck`, `InferJSDocInfo` and `CheckAccessControls` do with the bundled externs is taken from
  the prepared data. Java checks every statement of the externs in every compile. The passes report
  nothing there, except a strict missing property when that is enabled (then `TypeCheck` goes over
  them as before). Two sections of the data hold what they leave: the node types that `TypeCheck`
  sets and the JSDoc that `InferJSDocInfo` puts on types and properties, and the initialized
  constant properties that `CheckAccessControls` notes. The JSDoc is put there when `InferJSDocInfo`
  has its turn, since Java's `TypeCheck` of the user's externs does not see it yet. The data applies
  only when the recorded inference applied, no node of a bundled script and no statement appended to
  one changed since, every var of the externs has the recorded type, the properties that the
  inference defined still belong to the same types, the types changed only by new properties of the
  global `this` (which no expression of the externs reads) and of instances of named classes, with
  names that the externs do not look up and that no structural interface has, and the program
  declares no name that the externs look up (a qualified name that the inference of a function of
  the program declares, as for `Date.prototype.toISOString ? a : b`, may be one: only the check of an
  assignment looks it up, which then compares no types, and in the externs it finds nothing). The properties that the externs declare without a type
  (`Window.prototype.openDialog;`) are made after those of the program, so they are found by their
  owner and node; another declaration of one refuses the data. For `CheckAccessControls` the types
  must also be unchanged after `TypeCheck` and `InferJSDocInfo` went over the program (JSDoc on a
  type or property of the externs is a change), and no file may have a default visibility. The
  generator enables every other report of the passes and refuses data when one is made, when a pass
  changes a type or property (memos aside), or when an expression reads the type of the global
  `this`. `CLOSURE_RS_EXTERN_CHECKS=off` checks as before, `=verify` checks as Java does and compares
  the effects with the data; `CLOSURE_RS_TYPED_EXTERNS_LOG` logs `checks applied` and `access
  controls applied` or the reason. Test `typed_externs_checks_leave_the_ordinary_state` compares the
  types, JSDoc, node types, constants and diagnostics after both ways; golden cases
  `cli/tests/data/fuzz_regressions/extern-checks-*`.
- `jstype/js_type_registry/registered_types.rs`: the types registered for a property name (Java's
  `Map<Integer, JSType>`) are one entry without an allocation where a name has one type (6,300 of
  the externs' 8,600 lists). `jstype/js_type_registry/snapshot.rs`: a template type map in the data refers to an earlier
  one with the same keys, and says if the values resolve to themselves; the names that the externs
  look up are sorted arrays that the few names of the program are searched in. The tables of the
  registry, of `JSTypeReconserializer` and of the disambiguation graph get their usual size at once.
  `jscomp/serialization/color_pool.rs` (`runtime_has_name`): a runtime library type with 64 names or
  more is asked for a name in a set, made at the first question.
- `jscomp/head_start.rs`, `jscomp/compiler_executor.rs` (`run_on_waiting_thread`): the process's
  first thread only waits for the compiler thread. For a compilation with the browser externs
  (`SIMPLE` and `ADVANCED`) it prepares, with a few short-lived threads, what every such compilation
  needs while the compiler thread still reads its options. Memory: the kernel clears a page at its
  first use, so the threads touch the pages of one allocation (two with types) and free it before
  the compiler reserves the node arena, which waits for that (`wait_for_memory`). Only programs
  below 150 KB get this: larger ones are parsed on threads with memory of their own, and their peak
  memory grew by 3 to 7%. Tables: the `OnceLock`s that are decoded from embedded data at their first
  use. Whoever comes first makes a table, and what it holds does not depend on that. Nothing is
  prepared on a busy machine or with one CPU; the compiler then does everything itself.
  `CLOSURE_RS_HEAD_START=off` turns it off.
- `rhino/node/snapshot.rs` (`Ahead`, `FastBundle::read_ahead`): half of the time of loading the
  bundled externs went into their JSDoc infos and property lists. They depend on the arena only
  through node ids, and a compilation loads all the scripts, in order, before anything else, so the
  ids can be told beforehand: the head start's table thread reads the scripts for them.
  `append_script` takes a script read ahead only if its first id, the source file's name and the
  implicit template bound are the ones it was read for, and reads it itself otherwise or if nobody
  has; it waits for a script that is being read. The bound that was made ahead becomes the arena's
  when the script that introduces it is loaded. `build.rs` writes the names of the scripts on every
  build. `CLOSURE_RS_FAST_EXTERN_LOAD=off|verify` (`verify` compares each node, JSDoc and property
  list with the original snapshot); a unit test compares loads at the expected and at other places
  of the arena, and another checks that a compiler takes every script read ahead.
- `jscomp/compiler.rs` (`clear_js_type_registry`), `rhino/node/range_conversion.rs`
  (`take_replaced_props`): Java leaves the type registry, the typed scopes and the JSDoc that the
  conversion to optimization colors replaces to its garbage collector. They are dropped on the
  thread that waits for the compiler thread (`CompilerExecutor::drop_on_waiting_thread`), or at once
  if there is none, with one CPU or with `CLOSURE_RS_PARALLEL=off`. Their drop has no effect but to
  free memory.
- `jscomp/serialization/runtime_libraries.rs` (`prepare_types`): the string pool of the runtime
  library's types interns a string at its first use. Disambiguation asks for the names of every
  type's properties (about 8,000), so the thread that decodes the types ahead interns those too.
- `jscomp/source_file/bundled_script.rs` (`RenamedParams::prepare`): the 4,300 names that Normalize
  gives the parameters of the bundled externs are interned by the head start's table thread;
  Normalize interns each itself while that has not happened. Only without types: with them it saved
  half a percent, and the peak memory of some programs grew.
- `jscomp/head_start.rs` (`FIRST_BLOCK`): 16 MiB. The first 32 MiB of mimalloc's arena must also
  hold what the threads allocate meanwhile (about 5 MiB of JSDoc). What does not fit goes behind the
  blocks, and the allocator prefers that place afterwards, so a larger block raises the peak memory.
- `jscomp/compiler.rs` (`source_map_additions`, `ready_source_map`, `decode_input_maps_later`):
  with `--source_map_include_content` Java decodes each input source map as soon as the compiler knows
  it, to add the sources it holds to the output's source map. Here one helper thread decodes the
  maps while the compiler goes on; the additions (those of the inputs' own code too) wait in a list,
  in Java's order, because the last content given for a name wins. The list is worked off before
  anybody looks at the source map and before the errors are read or reported, always before any
  output is written; a map that cannot be decoded is only a warning, and the reports are sorted, so
  the later report cannot be told from Java's. Only if the text is the same until then: the runner
  vouches for the sources (`sources_stay_unchanged`; not with expected diagnostics, whose error
  manager depends on the order), each map file is in memory or a regular file, and a helper
  thread is to be had (`CLOSURE_RS_PARALLEL=off` decodes in place). A decode that panics is done
  again by the first user of the map, and panics there. The decoder's memory adds to the parser's,
  so the runner's maps are deferred only from 1 MiB of text on (below, the peak memory of some
  programs grew by 5% for 2 to 5% of the compiler thread's work) and never with type checking (3%
  with 3.7 MiB of text). A source waits only if it cannot fail to be read by then: under the runner's
  promise it is read when the map is written, else its code is in memory and came from no file.
  `CLOSURE_RS_DEFER_INPUT_MAPS=off` never defers, `all` defers maps of any size.
- `sourcemap/source_map_generator_v3.rs` (`source_content_pieces`), `sourcemap/util.rs`
  (`escape_part`): the helpers that escape `sourcesContent` share a long text in memory (256 Ki code
  units or more, such as the only source of a bundle's input map) in parts of 128 Ki. An escape
  depends on the unit and its neighbours, which each part reads from the whole text.
- `jscomp/syntactic_scope_cache.rs` (`copy_handed_out_global`, `copy_first_scripts_of_parent`),
  `jscomp/scope.rs` (`copy_as_rescanned`): a global scope that Java scans again is copied, with new
  scope and var objects, in two cases. A pass that asks for the global scope a second time gets a
  copy of the kept one, if that is still what a scan makes (the rules of
  `SyntacticScopeCache::reuse`; a pass that changed the scope has evicted it). The scope of the
  externs root is made of the first vars of the scope of the externs and the code: a scan declares
  the names script by script, the externs come first, and a later declaration of the same name
  changes nothing. Only if no extern script changed since or declares a Closure namespace, and if
  the scan of the externs is known to call no redeclaration handler. `CLOSURE_RS_GLOBAL_SCOPE_COPY=off`
  scans instead; `CLOSURE_RS_SCOPE_CACHE=verify` compares each copy with a scan.
- `CheckSideEffects.GetNoSideEffectExterns` walks the externs for the names of the functions
  marked `@nosideeffects`. For a bundled extern script the build records the names of those that a
  statement of one of three shapes declares (`/** @nosideeffects */ function f() {}`,
  `a.b = function() {};`, `var f = function() {};` with one plain empty function and without
  `JSCOMPILER_PRESERVE`): there the function's best JSDoc and its name can only be the recorded ones.
  The pass takes the names while the script's syntax, names and JSDoc are those of the build
  (`SnapshotUse::SyntaxNamesAndJsDoc`), and visits the script's other marked statements and all that
  was appended to it. The names go into the set when a call whose result is unused first asks for
  one. `CLOSURE_RS_NO_SIDE_EFFECT_NAMES=off` visits all marked statements; a unit test compares the
  names of every bundled script with those of a fresh parse.
- `scripts/pgo_build.sh --bolt`, `.github/workflows/release.yml`: the released Linux x64 binary is
  laid out again by LLVM BOLT after the profile-guided build: the training compiles of an
  instrumented copy count its branches, and the blocks and functions that run together are put next
  to each other. The new code takes the place of the old in the file: its functions are aligned
  to 16 bytes and those of the old code to 64, which leaves room for longer jumps between separated
  blocks. The output is the same either way.
- `jscomp/source_map_input.rs`, `sourcemap/{source_map_consumer_v3,base64_vlq}.rs`: on-disk UTF-8
  input source maps stream-parse directly from UTF-8 bytes without UTF-16 expansion or a Gson DOM,
  decoding Base64-VLQ from bytes, interning ASCII `sources`/`names` directly, and keeping
  `sourcesContent` as UTF-8 `Arc<String>` (lazily converted to UTF-16 on demand and eligible for
  background decoding at >= 256 KiB even under typechecking). Any non-canonical JSON, lone
  surrogate, `sections`, or `x_*` extension falls back to the UTF-16/Gson path
  (`CLOSURE_RS_FAST_INPUT_SOURCEMAP=off|on|verify`). `SourceMapConsumerV3::search` uses shift-based
  entry-index binary search.
- `sourcemap/{source_map_generator_v3,util}.rs`, `rhino/helper_threads.rs`, `jscomp/compiler.rs`,
  `cli/abstract_command_line_runner.rs`: parallel V3 slice builders store delta-zigzag-varint
  `CompactSegments` instead of 24 B `EmittedSeg` vectors and defer Base64-VLQ encoding into
  `ParallelV3Tail::write_to_consuming`, streaming VLQ slices and `sourcesContent` entries in
  bounded pipelines on a lazy `#![forbid(unsafe_code)]` persistent output worker pool
  (`CLOSURE_RS_POOL=off`, `ulimit -v`-safe, gated on >= 256 KiB emitted code or embedded sources
  and program node count excluding bundled externs) with ref-counted cross-chunk
  `SharedEscapedSources`, 16 KiB buffered `sources`/`names` emission, mapping-weighted multi-chunk
  slicing, and overlapped `.js`/`.js.map` writes.
- `rhino/{java_lang/double,node,rhino_string_pool}.rs`, `parsing/ir_factory.rs`:
  `IRFactory::normalize_number_at` parses decimal floats directly from `&[u16]` via stack-buffered
  `parse_double_units`; `PropRemapper` uses `LookupMap`, skips JSDoc without node references via
  `jsdoc_refers_to_nodes`, and rebuilds chains bottom-up in a single pass; scoped helper threads
  lazily initialize per-thread `RhinoStringPool` caches on first intern.
- `jscomp/{abstract_peephole_optimization,peephole_optimizations_pass,peephole_*,statement_fusion}.rs`:
  `PeepholeOptimizationsPass` devirtualizes the 9 built-in peephole passes into a concrete
  `PeepholeOp` enum (keeping `Custom(Box<dyn AbstractPeepholeOptimization>)` for tests), eliminating
  vtable dispatch, repeated token lookups, and no-op `has_new_features()` checks. On large builds
  (`!change_times_are_shown()`), parallel `&Ast` workers build an exact-post-order 8-byte
  `WorkItem` candidate worklist (`CLOSURE_RS_PEEPHOLE_WORKLIST=off|verify`) and filtered
  `postNormalizePeephole` block lists (`CLOSURE_RS_PEEPHOLE_LISTED=off|verify`);
  `latePeepholeOptimizations` drains `SyntacticScopeCache` coarsely after worklist execution so
  `varCheckValidity` skips stale queue replay. `CandidateRules` threads `remaining: u16` for early
  exit, and `PeepholeMinimizeConditions` / `PeepholeSubstituteAlternateSyntax` /
  `PeepholeReplaceKnownMethods` / `StatementFusion` add zero-allocation fast paths.
- `jscomp/{inline_functions,function_injector,function_argument_injector,expression_decomposer}.rs`:
  `InlineFunctions` replaces per-unit scans with O(1) `DeepUnitStamp` + cached `container_units`,
  cross-run `KeptCost` caching in `FunctionFactsCache`, read-only `ExpressionDecomposer` call-site
  prescreening, filtered `resolve_inline_conflicts`, pruned post-order Walk 3, direct
  `FunctionInjector::try_fast_mutate_block` (`CLOSURE_RS_FAST_BLOCK_INLINE=off|on|verify`), and
  Bloom-filtered single-pass `FunctionArgumentInjector`, with parallel workers gated at
  `root_chars >= 1_000_000`.
- `jscomp/{inline_and_collapse_properties,inline_properties,inline_simple_methods,optimize_calls,pure_function_identifier}.rs`,
  `jscomp/{es6_rewrite_class,es6_rewrite_destructuring,es6_for_of_converter,es6_rewrite_rest_parameters,es6_rewrite_spread_expressions,late_es6_to_es3_converter,rewrite_logical_assignment_operators_pass,rewrite_nullish_coalesce_operator,rewrite_optional_chaining_operator}.rs`:
  `Es6RewriteClass` gates `GlobalNamespace` and super-call rewriting on live `Token::SUPER` with a
  root-filtered namespace (`CLOSURE_RS_ES6_SUPER_FILTERED_GN=off|on|verify`), and 8 ES transpilers
  use `FocusedCallback` preserving `UniqueIdSupplier` order. `InlineAndCollapseProperties` uses
  guarded `skim_visits` for `FindDynamicallyImportedModules`, skips `decisions_log` locking when
  inactive, pre-marks exact live `CONST` destructuring aliases, and memoizes
  `AggressiveInlineAliases::maybe_inline_inner_name`. `InlineSimpleMethods`, `InlineProperties`,
  `OptimizeCalls` (parallel `SymbolUniverse` + radix merge + sharded incremental updates), and
  `PureFunctionIdentifier` (skipping Java `HashMap` bucket order when `!validate_artificial_purity`
  and coalescing parallel-resolved change scopes) use O(1) stamps, pool-ID bitsets/Blooms, and
  `root_chars >= 1_000_000` parallel thresholds.
- `jscomp/{code_generator,code_printer,code_consumer}.rs`: `append_char`, `add_ascii_no_newline`,
  `add_quoted_no_newline`, `WORD_CHAR_ASCII` and `fast_precedence` LUTs, single-digit integer fast
  path, zero-alloc `append_hex`/`region_matches`, and `inline_source_file_id` dedup in
  `MappedCodePrinter::track_licenses`.
- `jscomp/{reference_collector.rs,reference_collector/*,inline_variables.rs,inline_object_literals.rs,variable_reference_check.rs,infer_consts.rs}`:
  Single-wave arbitrary-height bottom-up DAG (`AtomicU32` + `OnceLock`) and thread-local scratch
  for `VariableReferenceCheck`/`InferConsts`, plus in-place handoff of extern-redeclared hoisted
  globals. `InlineVariables` short-circuits non-inlinable `NAME`-initialized aliases without
  dirtying outer `CleanSubtreeCache` frames, resolves negative cases on borrowed
  `&ReferenceCollection` before `StandardVarExpert` allocation, and skips clean `LOCALS_ONLY`
  scripts/functions. `ReferenceCollector` tracks dense `var_sat` saturation, shares a 4096-slot
  `lookup_kept_var_meta` cache, enables `Callback::passes_over`, and runs LPT-first `TreeScreener`
  with lazy parallel nested rescreening. `InlineObjectLiterals` validates clean functions
  structurally, uses `CleanSubtreeCache`/`FunctionReferenceCache` and a 4096-bit Bloom filter for
  hoisted reachability, and gates parallel precompute at `root_chars >= 1.5M..2M`.
- `jscomp/{var_check,process_defines,declared_global_externs_on_window,gather_extern_properties,normalize,ast_validator,es6_rewrite_modules,parallel_parse,compiler_input}.rs`,
  `jscomp/{modules/*,deps/*,source_file/bundled_externs.rs}`: `VarCheck` validates unchanged bundled
  externs via `ScriptNames::reference_name_refs()` and collects global vars directly in
  `varCheckValidity`; `ProcessDefines` (`Mode::OPTIMIZE`, `< 1M` chars) scans `&Ast` directly
  (`CLOSURE_RS_FAST_PROCESS_DEFINES=off|on|verify`); `DeclaredGlobalExternsOnWindow` caches copied
  non-constructor JSDocs by `Arc` identity; `GatherExternProperties` skips `NodeTraversal` on
  unchanged bundled externs and skips re-interning interned pool IDs; `Normalize` collects Pass 1
  globals directly and caps `gen_strings` interning to `<= 2` threads. `Es6RewriteModules` uses
  direct `RenameGlobalVars` with a Bloom `ShadowStack` and incremental `AccessorSummary` updates
  (`CLOSURE_RS_ES6_SKIP_GETTERS=off|verify`); `EsModuleProcessor`/`ModuleMapCreator`/`ModuleLoader`
  use direct scans, borrowed lookup caches, and ASCII path ordering; `parallel_parse` combines
  stat checks, prebuilds regex dependency info, and pipelines multi-file jobs in consumer order.
- `jscomp/{function_vars,structured_liveness,live_variables_analysis,control_flow_analysis,coalesce_variable_names,flow_sensitive_inline_variables,dead_assignments_elimination,default_name_generator,rename_properties,rename_vars,make_declared_names_unique}.rs`:
  `FunctionVars` handles implicit `arguments`/`exports`/`this`/`super` reads, `ControlFlowAnalysis`
  builds linear-function CFGs in O(k), `LiveVariablesAnalysis` uses inline 16-slot pool-ID lookups,
  and `structured_liveness` enables conservative `NESTED_FUNCTIONS` screening for DAE.
  `CoalesceVariableNames` skips `LiveRangeChecker` when `!has_write`; FSIV and DAE use coarse
  whole-script `UnitCache` entries (`>= 32` scripts, DAE parallel threshold `250_000` chars);
  `DefaultNameGenerator::generate_next_names_interned` batches generation under one lock;
  `RenameProperties`, `RenameVars`, and `ContextualRenameInverter` use pool-ID bitsets, flat
  worker-aggregated rewrite tables, unchanged bundled-extern fast paths, LPT scheduling, and
  zero-alloc `$jscomp$N` inversion.
- `jstype/src/{arrow_type,equality_checker,js_type,js_type_registry,js_type_registry/*,named_type,property,property_map,prototype_object_type,subtype_checker,union_type}.rs`,
  `jscomp/{typed_scope_creator.rs,typed_scope_creator/*,type_inference.rs,type_inference_pass.rs,type_check.rs,type_validator.rs,check_access_controls.rs,serialization/{color_pool,convert_types_to_colors,js_type_reconserializer}.rs}`:
  Compact inline `PropertyTable::One`, 4-element `UnionAlternates`/`ParameterList`, `LookupMap`
  `eq_cache`, hash-bucketed `SubtypeCache`, and zero-copy `CRSTXT07` `typed_externs.bin`
  (`StaticPropertyIndex` + RLE `extern_checks` + Section 11 `ExternColorIds`/`ExternAstProps`).
  `TypedScopeCreator` uses O(1) tombstoned `remove_all_deferred_actions`, fused
  `DirectFirstOrderAnalyzer` (`CLOSURE_RS_DIRECT_FOFA=off|verify`), and direct monomorphized scope
  walkers; `TypeInference` extends structured inference to `WHILE`/`DO`/`FOR*`/`SWITCH` loops
  (`CLOSURE_RS_ACYCLIC_INFERENCE=off|on|verify`) with shared `AcyclicInferenceScratch`;
  `JSTypeData`'s interior-mutable flags use `AtomicBool`/`AtomicU8` (`Relaxed`) enabling direct and
  LPT-scheduled parallel read-only `TypeCheck::js` (`CLOSURE_RS_PARALLEL_TYPECHECK=off|verify`,
  gated at `>= 250K` chars/thread) with deterministic serial replay; `CheckAccessControls` adds
  `passes_over`, per-`VarId` caching, and `WarningsGuard` gating (`CLOSURE_RS_FAST_ACCESS_CONTROLS=verify`);
  `ConvertTypesToColors`/`ColorPool` skip untyped `replace_jstypes_in_range` and use precomputed
  `ExternAstProps`/`ExternColorIds` and Bloom filters.
- `jscomp/remove_unused_code.rs`, `jscomp/remove_unused_code/parallel_leaf.rs`: expanded parallel
  `&Ast` `LeafSim` prefill for `LeafFunctionSummary` and property-gated `StagedSummary` (including
  ES6 classes/destructuring/default params, nested `StagedFallbacks`, Run 0 `split_big_fns`,
  per-function LPT work-stealing at `>= 16 KB`, `OUTER_REQUIRES_NO_FN_CLASS`/`OUTER_UNCOND_MARK`/
  `OUTER_REQUIRES_LOCAL_LITERAL`, and cached failed/aborted entries), fixpoint dead-property
  finalization (`LeafDeadProps`/`StagedDeadProps` with internal-pin `unsafe_dead_props` tracking),
  128-bit 3-hash Bloom accessor-drop pruning, zero-`Arc::clone` `fast_hit` replay, and 2-entry MRU
  per-scope `replay_scope_tables` lookup in `traverse_name_node`.
