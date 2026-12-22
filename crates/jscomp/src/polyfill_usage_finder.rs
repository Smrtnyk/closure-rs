/*
 * Copyright 2020 The Closure Compiler Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/PolyfillUsageFinder.java.

//! Detects all potential usages of polyfilled classes or methods. Port of
//! `PolyfillUsageFinder.java`.
use crate::{
    abstract_compiler::{AbstractCompiler, LifeCycleStage},
    coding_convention::CodingConvention,
    colors::{Color, ColorId, color_registry::ColorRegistry, standard_colors},
    compiler_options::LanguageMode,
    focused_traversal::PathMarks,
    guarded_callback::{GuardedCallback, GuardedCallbackSubclass},
    node_traversal::NodeTraversal,
    node_util::NodeUtil,
    parallel_parse,
    syntactic_scope_cache::SyntacticScopeCache,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_resources::resources::resource_loader::ResourceLoader;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument,
    java_lang::pattern::Pattern,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::VecDeque,
    sync::{Arc, LazyLock, Mutex},
};

/// Rust-only (performance divergence): controls the parallel `&Ast` scan in
/// `PolyfillUsageFinder::traverse_excluding_guarded` (`CLOSURE_RS_POLYFILL_FAST=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PolyfillFastMode {
    On,
    Off,
    Verify,
}

static POLYFILL_FAST_MODE: LazyLock<PolyfillFastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_POLYFILL_FAST").as_deref() {
            Ok("off") => PolyfillFastMode::Off,
            Ok("verify") => PolyfillFastMode::Verify,
            _ => PolyfillFastMode::On,
        },
    );

/// Rust-only (performance divergence): 256-bit 2-probe Bloom filter over `(len, first, mid, last)`
/// UTF-16 code units, rejecting ~90%+ of non-polyfill `NAME`/`GETPROP` strings in O(1) without
/// hashing the full string or probing a hash table.
#[derive(Clone, Copy, Debug, Default)]
struct Bloom256([u64; 4]);

impl Bloom256 {
    #[inline]
    fn probe(units: &[u16]) -> (usize, u64, usize, u64) {
        let len = units.len();
        let first = u64::from(units.first().copied().unwrap_or(0));
        let last = u64::from(units.last().copied().unwrap_or(0));
        let mid = u64::from(units.get(len >> 1).copied().unwrap_or(0));
        let h =
            ((len as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ first ^ (last << 16) ^ (mid << 32))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let b1 = (h >> 56) as usize;
        let b2 = ((h >> 48) & 0xff) as usize;
        (b1 >> 6, 1u64 << (b1 & 63), b2 >> 6, 1u64 << (b2 & 63))
    }

    #[inline]
    fn insert(&mut self, s: &JsString) {
        let (w1, m1, w2, m2) = Self::probe(s.as_units());
        self.0[w1] |= m1;
        self.0[w2] |= m2;
    }

    #[inline]
    fn may_contain(&self, s: &JsString) -> bool {
        let (w1, m1, w2, m2) = Self::probe(s.as_units());
        (self.0[w1] & m1) != 0 && (self.0[w2] & m2) != 0
    }
}

/// Represents a single polyfill: specifically, for a native symbol, a set of native and polyfill
/// versions, and a library to ensure is injected if the output version is less than the native
/// version.
// port: PolyfillUsageFinder.Polyfill
#[derive(Debug)]
pub struct Polyfill {
    /// The full name of the polyfill, e.g `Map` or `String.prototype.includes`
    pub native_symbol: JsString,

    /// The language version at (or above) which the native symbol is available and sufficient. If
    /// the language out flag is at least as high as {@code nativeVersion} then the polyfill is not
    /// needed. This string should be one of those returned by FeatureSet.version().
    pub native_version: String,

    /// The required language version for the polyfill to work. This should not be higher than {@code
    /// nativeVersion}, but may be the same in cases where there is no polyfill provided. This is
    /// used to emit a warning if the language out flag is too low. This string should be one of
    /// those returned by FeatureSet.version().
    pub polyfill_version: String,

    /// Runtime library to inject for the polyfill, e.g. "es6/map".
    pub library: String,

    pub kind: Kind,

    /// Rust-only (performance divergence): precomputed `FeatureSet::value_of(&native_version)`.
    pub(crate) native_feature_set: Option<FeatureSet>,

    /// Rust-only (performance divergence): precomputed `FeatureSet::value_of(&polyfill_version)`.
    pub(crate) polyfill_feature_set: Option<FeatureSet>,

    /// Rust-only (performance divergence): precomputed `native_symbol.starts_with("Iterator.prototype.")`.
    pub(crate) is_iterator_prototype: bool,
}

// port: PolyfillUsageFinder.Polyfill.Kind
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    STATIC, // Map or Array.of
    METHOD, // String.prototype.includes
}

impl Polyfill {
    // port: PolyfillUsageFinder.Polyfill#Polyfill
    pub fn new(
        native_symbol: JsString,
        native_version: String,
        polyfill_version: String,
        library: String,
        kind: Kind,
    ) -> Self {
        let native_feature_set = FeatureSet::value_of(&native_version).ok();
        let polyfill_feature_set = FeatureSet::value_of(&polyfill_version).ok();
        let is_iterator_prototype = native_symbol.starts_with("Iterator.prototype.");
        Self {
            native_symbol,
            native_version,
            polyfill_version,
            library,
            kind,
            native_feature_set,
            polyfill_feature_set,
            is_iterator_prototype,
        }
    }
}

#[derive(Debug)]
struct MethodPolyfills {
    guard_name: JsString,
    guard_id: u32,
    definitions: Vec<Arc<Polyfill>>,
}

#[derive(Debug)]
struct StaticPolyfill {
    polyfill: Arc<Polyfill>,
    guard_id: u32,
}

/// Maps from polyfill names to the actual Polyfill object.
// port: PolyfillUsageFinder.Polyfills
#[derive(Debug)]
pub struct Polyfills {
    // Map of method polyfills, keyed by native method name.
    methods: LookupMap<JsString, MethodPolyfills>,
    // Map of static polyfills, keyed by fully-qualified native name.
    statics: LookupMap<JsString, StaticPolyfill>,
    // Set of suffixes of qualified names.
    suffixes: LookupSet<JsString>,
    // Possible first components of static polyfills and explicit global prefixes.
    roots: LookupSet<JsString>,
    // Rust-only (performance divergence): Bloom filters for O(1) miss rejection on hot AST walks.
    statics_bloom: Bloom256,
    getprop_bloom: Bloom256,
    suffixes_bloom: Bloom256,
    roots_bloom: Bloom256,
    num_guard_ids: usize,
    // Map of all polyfills, keyed by their native version (the first ECMAScript spec version in
    // which they are defined)
    by_native_version: IndexMap<String, Vec<Arc<Polyfill>>>,
}

impl Polyfills {
    // port: PolyfillUsageFinder.Polyfills#Polyfills
    fn new(
        methods: IndexMap<JsString, Vec<Arc<Polyfill>>>,
        statics: IndexMap<JsString, Arc<Polyfill>>,
        by_native_version: IndexMap<String, Vec<Arc<Polyfill>>>,
    ) -> Self {
        let mut suffixes: LookupSet<JsString> = LookupSet::default();
        let mut suffixes_bloom = Bloom256::default();
        let mut getprop_bloom = Bloom256::default();
        let mut roots: LookupSet<JsString> = LookupSet::default();
        let mut roots_bloom = Bloom256::default();
        let mut statics_bloom = Bloom256::default();

        for name in statics.keys() {
            statics_bloom.insert(name);
            let suffix =
                name.substring_from((name.last_index_of_char(u16::from(b'.')) + 1) as usize);
            suffixes_bloom.insert(&suffix);
            getprop_bloom.insert(&suffix);
            suffixes.insert(suffix);

            let root = match name.as_units().iter().position(|&c| c == u16::from(b'.')) {
                None => name.clone(),
                Some(end) => name.substring(0, end),
            };
            roots_bloom.insert(&root);
            roots.insert(root);
        }
        for prefix in GLOBAL_NAMES {
            let root = JsString::from(prefix.split_once('.').unwrap().0);
            roots_bloom.insert(&root);
            roots.insert(root);
        }

        let mut next_guard_id = 0u32;
        let mut statics_map: LookupMap<JsString, StaticPolyfill> =
            LookupMap::with_capacity(statics.len());
        for (name, polyfill) in statics {
            let guard_id = next_guard_id;
            next_guard_id += 1;
            statics_map.insert(name, StaticPolyfill { polyfill, guard_id });
        }

        let mut methods_map: LookupMap<JsString, MethodPolyfills> =
            LookupMap::with_capacity(methods.len());
        for (name, definitions) in methods {
            getprop_bloom.insert(&name);
            let guard_name = JsString::from(".").concat(&name);
            let guard_id = next_guard_id;
            next_guard_id += 1;
            methods_map.insert(
                name,
                MethodPolyfills {
                    guard_name,
                    guard_id,
                    definitions,
                },
            );
        }

        Self {
            methods: methods_map,
            statics: statics_map,
            suffixes,
            roots,
            statics_bloom,
            getprop_bloom,
            suffixes_bloom,
            roots_bloom,
            num_guard_ids: next_guard_id as usize,
            by_native_version,
        }
    }

    /// Builds a Polyfills instance from a polyfill table, which is a simple
    /// text file with lines containing space-separated tokens:
    ///   [NATIVE_SYMBOL] [NATIVE_VERSION] [POLYFILL_VERSION] [LIBRARY]
    /// For example,
    ///   Array.prototype.fill es6 es3 es6/array/fill
    ///   Map es6 es3 es6/map
    ///   WeakMap es6 es6
    /// The last line, WeakMap, does not have a polyfill available, so the
    /// library token is empty.
    // port: PolyfillUsageFinder.Polyfills#fromTable
    pub fn from_table(table: &str) -> Polyfills {
        let mut methods: IndexMap<JsString, Vec<Arc<Polyfill>>> = IndexMap::<_, _>::default();
        let mut statics: IndexMap<JsString, Arc<Polyfill>> = IndexMap::<_, _>::default();
        let mut by_native_version: IndexMap<String, Vec<Arc<Polyfill>>> =
            IndexMap::<_, _>::default();
        for line in table.split('\n').filter(|s| !s.is_empty()) {
            let tokens = java_trim(line)
                .split(' ')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            if tokens.len() == 1 && tokens[0].is_empty() {
                continue;
            } else if tokens.len() < 3 {
                panic!("Invalid table: too few tokens on line: {line}");
            }
            let symbol = tokens[0];
            let is_prototype_method = symbol.contains(".prototype.");
            let native_version_str = tokens[1];
            let polyfill_version_str = tokens[2];
            let polyfill = Arc::new(Polyfill::new(
                JsString::from(symbol),
                native_version_str.to_string(),
                polyfill_version_str.to_string(),
                if tokens.len() > 3 {
                    tokens[3].to_string()
                } else {
                    String::new()
                },
                if is_prototype_method {
                    Kind::METHOD
                } else {
                    Kind::STATIC
                },
            ));
            if is_prototype_method {
                methods
                    .entry(JsString::from(&*without_prototype_prefix(symbol)))
                    .or_default()
                    .push(polyfill.clone());
            } else {
                // ImmutableMap.Builder#buildOrThrow rejects duplicate keys.
                if statics.contains_key(&JsString::from(symbol)) {
                    panic!("Multiple entries with same key: {symbol}");
                }
                statics.insert(JsString::from(symbol), polyfill.clone());
            }
            by_native_version
                .entry(native_version_str.to_string())
                .or_default()
                .push(polyfill);
        }
        Polyfills::new(methods, statics, by_native_version)
    }

    /// Rust-only (performance divergence): the jar's polyfill table `js/polyfills.txt` through
    /// [`Polyfills::from_table`], parsed once per process. The RewritePolyfills, IsolatePolyfills
    /// and RemoveUnusedCode constructors each load and parse it in Java (the three classes are in
    /// one package, so it is the same resource); the table never changes and `Polyfills` is not
    /// modified after it is built.
    pub fn from_jar_table() -> Arc<Polyfills> {
        static TABLE: LazyLock<Arc<Polyfills>> = LazyLock::new(|| {
            Arc::new(Polyfills::from_table(&ResourceLoader::load_text_resource(
                "com.google.javascript.jscomp.RewritePolyfills",
                "js/polyfills.txt",
            )))
        });
        Arc::clone(&TABLE)
    }

    // port: PolyfillUsageFinder.Polyfills#getPolyfillsNewerThan
    pub fn get_polyfills_newer_than(&self, language_mode: LanguageMode) -> Vec<Arc<Polyfill>> {
        let feature_set = language_mode.to_feature_set();
        let mut result = Vec::new();

        for (native_version_str, polyfills) in &self.by_native_version {
            let polyfill_native_feature_set =
                get_polyfill_supported_feature_set(native_version_str);
            if !feature_set.contains(polyfill_native_feature_set) {
                result.extend(polyfills.iter().cloned());
            }
        }
        result
    }
}

/// `symbol.replaceAll(".*\\.prototype\\.", "")` in Polyfills#fromTable, for a `symbol` that
/// contains `.prototype.`.
///
/// Rust-only (performance divergence): without a regular expression, whose compilation and 149
/// searches cost more than the rest of the table. The greedy `.*` ends the first match at the last
/// `.prototype.`, and nothing after it matches. `.` stops at line terminators, so the match starts
/// after the last one before that.
fn without_prototype_prefix(symbol: &str) -> Cow<'_, str> {
    const PROTOTYPE: &str = ".prototype.";
    if symbol.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Cow::Owned(
            Pattern::compile(".*\\.prototype\\.")
                .matcher(symbol)
                .replace_all(""),
        );
    }
    let start = symbol.rfind(PROTOTYPE).unwrap() + PROTOTYPE.len();
    Cow::Borrowed(&symbol[start..])
}

// Java String#trim: removes leading and trailing characters <= ' '.
fn java_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c <= ' ')
}

/// Converts a polyfill native version string as passed to $jscomp.polyfill, e.g. "es6", to a
/// FeatureSet.
// port: PolyfillUsageFinder#getPolyfillSupportedFeatureSet
pub fn get_polyfill_supported_feature_set(native_version_str: &str) -> FeatureSet {
    // When calculating whether a polyfill should be included for a given language_out associated
    // with a BFSY, we want to also compare using a BFSY FeatureSet. Needed because BFSY FeatureSets
    // often exclude features but the ES20XX FeatureSets do not meaning we could unnecessarily
    // include polyfills that, in reality, could be excluded.
    FeatureSet::browser_feature_set_value_of(native_version_str)
        .unwrap_or_else(|e| panic!("{e}"))
        .without(Feature::MODULES)
}

// port: PolyfillUsageFinder.PolyfillUsage
#[derive(Clone, Debug)]
pub struct PolyfillUsage {
    polyfill: Arc<Polyfill>,
    node: NodeId,
    name: JsString,
    is_explicit_global: bool,
}

impl PolyfillUsage {
    // port: PolyfillUsageFinder.PolyfillUsage#PolyfillUsage
    pub fn new(
        polyfill: Arc<Polyfill>,
        node: NodeId,
        name: JsString,
        is_explicit_global: bool,
    ) -> Self {
        Self {
            polyfill,
            node,
            name,
            is_explicit_global,
        }
    }

    // port: PolyfillUsageFinder.PolyfillUsage#createExplicit
    fn create_explicit(polyfill: Arc<Polyfill>, node: NodeId, name: JsString) -> Self {
        Self::new(polyfill, node, name, /* isExplicitGlobal= */ true)
    }

    // port: PolyfillUsageFinder.PolyfillUsage#createNonExplicit
    fn create_non_explicit(polyfill: Arc<Polyfill>, node: NodeId, name: JsString) -> Self {
        Self::new(polyfill, node, name, /* isExplicitGlobal= */ false)
    }

    // port: PolyfillUsageFinder.PolyfillUsage#polyfill
    pub fn polyfill(&self) -> &Arc<Polyfill> {
        &self.polyfill
    }

    // port: PolyfillUsageFinder.PolyfillUsage#node
    pub fn node(&self) -> NodeId {
        self.node
    }

    // port: PolyfillUsageFinder.PolyfillUsage#name
    pub fn name(&self) -> &JsString {
        &self.name
    }

    // port: PolyfillUsageFinder.PolyfillUsage#isExplicitGlobal
    pub fn is_explicit_global(&self) -> bool {
        self.is_explicit_global
    }
}

/// The `Consumer<PolyfillUsage>` of the traversal methods. It receives the compiler because Rust
/// consumers cannot capture it (DESIGN §6).
pub type PolyfillConsumer<'a> = dyn FnMut(&mut AbstractCompiler, PolyfillUsage) + 'a;

/// Rust-only (performance divergence): what `traverse_only_guarded_cached` found in the functions
/// it traversed, kept by the caller between its traversals of a normalized tree.
#[derive(Default)]
pub(crate) struct GuardedPolyfillUsageCache {
    /// `disambiguate_properties` and whether colors exist: both select the usages passed on.
    environment: Option<(bool, bool)>,
    functions: IndexMap<NodeId, GuardedFunctionUsages>,
}

/// The guarded usages in one function that the traversal reached with nothing guarded and no
/// conditional linked (`GuardedCallbackSubclass::enter_function`), so that they depend on its
/// subtree alone.
struct GuardedFunctionUsages {
    /// The function's change stamp when it was traversed.
    stamp: u32,
    /// Every function below it then, with its change stamp. A function is a change scope of its
    /// own, and one added later changes the scope it is added to, which is one of these.
    nested: Arc<[(NodeId, u32)]>,
    /// The usages passed on, in order.
    usages: Arc<[PolyfillUsage]>,
}

/// Where the caller keeps its `GuardedPolyfillUsageCache`.
pub(crate) type GuardedPolyfillUsageCacheOf =
    fn(&mut AbstractCompiler) -> &mut GuardedPolyfillUsageCache;

pub struct PolyfillUsageFinder {
    polyfills: Arc<Polyfills>,
    disambiguate_properties: bool,
    registry: Option<Arc<ColorRegistry>>,

    // Safe as an instance field because PolyfillUsageFinder is single-threaded,
    // hasInSupertypesList only re-enters via direct recursion, and every added element is removed
    // in the finally block before returning, leaving the set empty between top-level calls
    // (avoiding per-call allocation). The calls nest, so the set is kept as a stack.
    has_in_supertypes_list_seen_set: RefCell<Vec<Color>>,
    /// Rust-only (performance divergence): memoizes `is_disjoint_from_iterator_color` for
    /// non-union `ColorId`s across the pass.
    iterator_disjoint_cache: RefCell<LookupMap<ColorId, bool>>,
}

impl PolyfillUsageFinder {
    // port: PolyfillUsageFinder#PolyfillUsageFinder
    pub fn new(
        compiler: &AbstractCompiler,
        polyfills: Arc<Polyfills>,
        disambiguate_properties: bool,
    ) -> Self {
        Self {
            polyfills,
            disambiguate_properties,
            registry: if compiler.has_optimization_colors() {
                Some(Arc::clone(compiler.get_color_registry()))
            } else {
                None
            },
            has_in_supertypes_list_seen_set: RefCell::new(Vec::new()),
            iterator_disjoint_cache: RefCell::new(LookupMap::new()),
        }
    }

    /// Passes all polyfill usages found, in postorder, to the given polyfillConsumer
    ///
    /// <p>Excludes polyfill usages behind a guard, like {@code if (Promise) return
    /// Promise.resolve('ok');}
    // port: PolyfillUsageFinder#traverseExcludingGuarded
    pub fn traverse_excluding_guarded(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        polyfill_consumer: &mut PolyfillConsumer<'_>,
    ) {
        let mode = *POLYFILL_FAST_MODE;
        if mode != PolyfillFastMode::Off
            && root.is_root(compiler)
            && compiler.get_coding_convention().property_tests_are_pure()
            && let Some(scripts) = collect_script_children(compiler, root)
        {
            if mode == PolyfillFastMode::Verify {
                let mut fast_usages = Vec::new();
                self.traverse_excluding_guarded_parallel(compiler, root, &scripts, &mut |_, u| {
                    fast_usages.push(u);
                });
                let mut serial_usages = Vec::new();
                NodeTraversal::traverse(
                    compiler,
                    root,
                    &mut Traverser::new(
                        self,
                        &mut |_, u| serial_usages.push(u),
                        Guard::ONLY_UNGUARDED,
                    ),
                );
                let key = |u: &PolyfillUsage| {
                    (
                        u.node,
                        u.polyfill.native_symbol.clone(),
                        u.name.clone(),
                        u.is_explicit_global,
                    )
                };
                let fast_keys: Vec<_> = fast_usages.iter().map(key).collect();
                let serial_keys: Vec<_> = serial_usages.iter().map(key).collect();
                assert_eq!(
                    fast_keys, serial_keys,
                    "CLOSURE_RS_POLYFILL_FAST=verify: parallel scan diverged from serial traversal"
                );
                for usage in fast_usages {
                    polyfill_consumer(compiler, usage);
                }
                return;
            }
            self.traverse_excluding_guarded_parallel(compiler, root, &scripts, polyfill_consumer);
            return;
        }
        NodeTraversal::traverse(
            compiler,
            root,
            &mut Traverser::new(self, polyfill_consumer, Guard::ONLY_UNGUARDED),
        );
    }

    /// Rust-only (performance divergence): parallel per-script `&Ast` scan for
    /// `traverse_excluding_guarded`. Because `GuardedCallback` resets context at every `ROOT` ->
    /// `SCRIPT` boundary and `ROOT` cannot carry guards, scripts are independent except for
    /// unnormalized global variable shadowing (which is tracked via `global_declared_roots` and
    /// falls back to exact serial `NodeTraversal` when any collision occurs).
    fn traverse_excluding_guarded_parallel(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        scripts: &[NodeId],
        polyfill_consumer: &mut PolyfillConsumer<'_>,
    ) {
        let is_normalized = compiler.get_life_cycle_stage() == LifeCycleStage::NORMALIZED;
        let script_chars: usize = scripts
            .iter()
            .map(|&s| s.get_length(compiler).max(0) as usize)
            .sum();
        let threads = parallel_parse::parallel_thread_count_for_chars(
            scripts.len(),
            2,
            script_chars,
            750_000,
            8,
        );
        let ast: &Ast = compiler;
        let cc: &dyn CodingConvention = compiler.get_coding_convention();
        let polyfills = &self.polyfills;
        let registry = &self.registry;
        let disambiguate_properties = self.disambiguate_properties;

        let marks_to_reuse: Mutex<Vec<PathMarks>> = Mutex::default();
        let buckets = parallel_parse::run_scoped_indexed(
            "polyfill-scan",
            threads,
            scripts,
            |_idx, &script| {
                let marks = marks_to_reuse.lock().unwrap().pop();
                let mut scanner = FastGuardedScanner::new(
                    polyfills,
                    registry,
                    disambiguate_properties,
                    is_normalized,
                    marks.unwrap_or_default(),
                );
                scanner.scan_script(ast, cc, script);
                let (result, marks) = scanner.into_result();
                marks_to_reuse.lock().unwrap().push(marks);
                Some(result)
            },
        );
        let mut per_script: Vec<Option<ScriptScanResult>> =
            (0..scripts.len()).map(|_| None).collect();
        for bucket in buckets {
            for (idx, res) in bucket {
                per_script[idx] = Some(res);
            }
        }

        if !is_normalized {
            let mut global_declared: LookupSet<JsString> = LookupSet::default();
            if polyfills.roots.contains(&JsString::from("arguments")) {
                global_declared.insert(JsString::from("arguments"));
            }
            for res in per_script.iter().flatten() {
                for name in &res.global_declared_roots {
                    global_declared.insert(name.clone());
                }
            }
            // If any script had a non-explicit static candidate shadowed by a global declaration,
            // fall back to full serial `NodeTraversal` over `root` so cross-script global scopes
            // are resolved identically.
            let any_global_collision = !global_declared.is_empty()
                && per_script.iter().flatten().any(|res| {
                    res.non_explicit_static_roots
                        .iter()
                        .any(|r| global_declared.contains(r))
                });
            if any_global_collision {
                NodeTraversal::traverse(
                    compiler,
                    root,
                    &mut Traverser::new(self, polyfill_consumer, Guard::ONLY_UNGUARDED),
                );
                return;
            }
        }

        for (idx, &script) in scripts.iter().enumerate() {
            let res = per_script[idx].take().unwrap();
            if !is_normalized && res.has_local_shadow_collision() {
                NodeTraversal::traverse(
                    compiler,
                    script,
                    &mut Traverser::new(self, polyfill_consumer, Guard::ONLY_UNGUARDED),
                );
            } else {
                for usage in res.usages {
                    polyfill_consumer(compiler, usage);
                }
            }
        }
    }

    /// Passes all polyfill usages found, in postorder, to the given polyfillConsumer
    ///
    /// <p>Includes polyfill usages that are behind a guard, like {@code if (Promise) return
    /// Promise.resolve('ok');}
    // port: PolyfillUsageFinder#traverseIncludingGuarded
    pub fn traverse_including_guarded(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        polyfill_consumer: &mut PolyfillConsumer<'_>,
    ) {
        NodeTraversal::traverse(
            compiler,
            root,
            &mut Traverser::new(self, polyfill_consumer, Guard::ALL),
        );
    }

    /// Passes all polyfill usages found, in postorder, to the given polyfillConsumer
    ///
    /// <p>Only includes polyfill usages that are behind a guard, like {@code if (Promise) return
    /// Promise.resolve('ok');}
    // port: PolyfillUsageFinder#traverseOnlyGuarded
    pub fn traverse_only_guarded(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        polyfill_consumer: &mut PolyfillConsumer<'_>,
    ) {
        let mut traverser = Traverser::new(self, polyfill_consumer, Guard::ONLY_GUARDED);
        // In a normalized tree, checking a polyfill name never creates a scope.
        traverser.skip_unguardable_nodes =
            compiler.get_life_cycle_stage() == LifeCycleStage::NORMALIZED;
        NodeTraversal::traverse(compiler, root, &mut traverser);
    }

    /// Rust-only (performance divergence): `traverse_only_guarded` for a normalized tree that is
    /// traversed again and again (`RemoveUnusedCode`). A function whose subtree has not changed
    /// since an earlier traversal, and that is reached with nothing guarded and no conditional
    /// linked, is not traversed again: its usages are passed on from `cache`.
    ///
    /// Rust-only (performance divergence): with `deferred`, it does not traverse an isolated
    /// function that it reaches outside every function it records and has no usages kept for,
    /// but adds it to `deferred`: the guarded usages in such a function depend on its subtree
    /// alone, and its traversal leaves no guard behind (see
    /// `GuardedCallbackSubclass::enter_function`), so it can be traversed later, as a root
    /// (`root` itself is then such a function), when a usage in it is asked about.
    pub(crate) fn traverse_only_guarded_cached(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        cache: GuardedPolyfillUsageCacheOf,
        deferred: Option<&mut IndexSet<NodeId>>,
        polyfill_consumer: &mut PolyfillConsumer<'_>,
    ) {
        if compiler.get_life_cycle_stage() != LifeCycleStage::NORMALIZED {
            self.traverse_only_guarded(compiler, root, polyfill_consumer);
            return;
        }
        let environment = (self.disambiguate_properties, self.registry.is_some());
        let kept = cache(compiler);
        if kept.environment != Some(environment) {
            kept.functions.clear();
            kept.environment = Some(environment);
        }
        let mut traverser = Traverser::new(self, polyfill_consumer, Guard::ONLY_GUARDED);
        traverser.skip_unguardable_nodes = true;
        traverser.function_cache = Some(cache);
        if deferred.is_some() && root.is_function(compiler) {
            traverser.function_root = Some(root);
        }
        traverser.deferred = deferred;
        NodeTraversal::traverse(compiler, root, &mut traverser);
    }

    // port: PolyfillUsageFinder#maybeCreateStaticPolyfillUsageForGetPropChain
    fn maybe_create_static_polyfill_usage_for_get_prop_chain(
        &self,
        traversal: &mut NodeTraversal<'_>,
        get_prop_node: NodeId,
    ) -> Option<PolyfillUsage> {
        check_argument!(
            get_prop_node.is_get_prop(traversal) || get_prop_node.is_opt_chain_get_prop(traversal),
            &get_prop_node.to_string(traversal)
        );
        let prop_name = get_prop_node.get_string_ref(traversal);
        if !self.polyfills.suffixes_bloom.may_contain(prop_name)
            || !self.polyfills.suffixes.contains(prop_name)
        {
            // Save execution time by bailing out early if the property name at the end of the chain
            // doesn't match any of the known polyfills.
            return None;
        }
        // Find the receiver before building a qualified name. Most matching suffixes occur
        // on ordinary expressions or on names that cannot begin a static polyfill.
        let mut owner_node = get_prop_node
            .get_first_child(traversal)
            .expect("getprop owner");
        while owner_node.is_get_prop(traversal) || owner_node.is_opt_chain_get_prop(traversal) {
            owner_node = owner_node
                .get_first_child(traversal)
                .expect("getprop owner");
        }
        if !owner_node.is_name(traversal) {
            return None;
        }
        let root_name = owner_node.get_string_ref(traversal);
        // A synthetic NAME can itself contain dots. The complete textual lookup below
        // handles that case, as well as optional chains.
        if (!self.polyfills.roots_bloom.may_contain(root_name)
            || !self.polyfills.roots.contains(root_name))
            && !root_name.as_units().contains(&u16::from(b'.'))
        {
            return None;
        }
        let root_name = root_name.clone();
        let mut components = VecDeque::new();
        let mut part = get_prop_node;
        while part != owner_node {
            components.push_front(part.get_string(traversal));
            part = part.get_first_child(traversal).expect("getprop owner");
        }
        components.push_front(root_name.clone());
        let full_name = join_dot(&components);
        let global_prefix = find_global_prefix(&full_name);
        if let Some(global_prefix) = global_prefix {
            // The full name starts with a known global value, like `goog.global.` or `globalThis.`.
            // We must strip that off before matching with the known polyfill names.
            // (Note that the connecting '.' is included and will also be stripped.)
            // Also, the presence of the explicit global value name means we don't have to check the
            // scope for a shadowing variable as we do below.
            let entry = self
                .polyfills
                .statics
                .get(&full_name.substring_from(global_prefix.len()));
            if let Some(entry) = entry {
                return Some(PolyfillUsage::create_explicit(
                    entry.polyfill.clone(),
                    get_prop_node,
                    entry.polyfill.native_symbol.clone(),
                ));
            }
        } else {
            let entry = self.polyfills.statics.get(&full_name);
            if let Some(entry) = entry {
                // If we see a declaration of the name, then it is defined by the source code,
                // and we won't count it as a reference to our polyfill.
                // Checking the scope is relatively expensive, so we don't want to do it until
                // we've confirmed that this node looks like it could be a polyfill reference.
                if self.is_polyfill_visible_in_scope(traversal, &root_name) {
                    return Some(PolyfillUsage::create_non_explicit(
                        entry.polyfill.clone(),
                        get_prop_node,
                        entry.polyfill.native_symbol.clone(),
                    ));
                }
            }
        }
        None
    }

    /// @return Whether the Polyfill name is visible in the current scope.
    // port: PolyfillUsageFinder#isPolyfillVisibleInScope
    fn is_polyfill_visible_in_scope(
        &self,
        t: &mut NodeTraversal<'_>,
        global_name: &JsString,
    ) -> bool {
        // This class is only supposed to traverse over actual sources, not externs,
        // so it shouldn't see the declarations of the things being polyfilled.

        // If the AST is normalized we can avoid building the scope (which is relatively expensive)
        // and rely on the normalization guarantee that every name in AST is unique.

        // NOTE: there is an edge case that we are purposely ignoring here.  This pass expects
        // the traverse the AST without externs, this creates a distinction between undeclared variables
        // (externs) and symbols in the global scope (internal globals).  So then against the
        // un-normalized AST for detecting whether to inject Polyfills, it won't inject,  if there is a
        // global declaration of the same name.  But when removing Polyfills (which happens when the
        // AST is normalized), it won't try to remove these same Polyfills if they were present,
        // because the scope distinction isn't used.  This doesn't change behavior because they
        // wouldn't have been injected in the first place.

        if t.get_compiler().get_life_cycle_stage() == LifeCycleStage::NORMALIZED {
            return true;
        }
        let scope = t.get_scope();
        scope.get_var(t.get_compiler(), global_name).is_none()
    }
}

// `String.join(".", components)`
fn join_dot(components: &VecDeque<JsString>) -> JsString {
    let mut units: Vec<u16> = Vec::new();
    for (i, component) in components.iter().enumerate() {
        if i > 0 {
            units.push(u16::from(b'.'));
        }
        units.extend_from_slice(component.as_units());
    }
    JsString::from_units(units)
}

// port: PolyfillUsageFinder.Guard
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guard {
    ONLY_GUARDED,
    ONLY_UNGUARDED,
    ALL,
}

impl Guard {
    // port: PolyfillUsageFinder.Guard#shouldInclude
    fn should_include(self, is_guarded: bool) -> bool {
        match self {
            Guard::ALL => true,
            Guard::ONLY_GUARDED => is_guarded,
            Guard::ONLY_UNGUARDED => !is_guarded,
        }
    }
}

// port: PolyfillUsageFinder.Traverser
struct Traverser<'a, 'c> {
    base: GuardedCallback<JsString>,
    outer: &'a PolyfillUsageFinder,
    polyfill_consumer: &'a mut PolyfillConsumer<'c>,
    // Whether to emit usages like Promise in `if (Promise) return Promise.resolve('ok');}`
    include_guarded_usages: Guard,
    skip_unguardable_nodes: bool,
    /// Rust-only (performance divergence): set by `traverse_only_guarded_cached`.
    function_cache: Option<GuardedPolyfillUsageCacheOf>,
    /// The isolated functions being traversed, outermost first, each with the lengths of
    /// `usage_log` and `function_log` when it was entered.
    recording: Vec<(NodeId, usize, usize)>,
    /// The usages passed on since the outermost function of `recording` was entered.
    usage_log: Vec<PolyfillUsage>,
    /// The functions reached since then, with their change stamps.
    function_log: Vec<(NodeId, u32)>,
    /// How many of the functions of `recording`, counted from the outermost, contain a usage
    /// that was decided by the color of a node. A color is not part of a function's change
    /// stamp, so what was found in these functions is not kept.
    color_dependent: usize,
    /// Rust-only (performance divergence): see `PolyfillUsageFinder::traverse_only_guarded_cached`.
    deferred: Option<&'a mut IndexSet<NodeId>>,
    function_root: Option<NodeId>,
}

impl<'a, 'c> Traverser<'a, 'c> {
    // port: PolyfillUsageFinder.Traverser#Traverser
    fn new(
        outer: &'a PolyfillUsageFinder,
        polyfill_consumer: &'a mut PolyfillConsumer<'c>,
        include_guarded_usages: Guard,
    ) -> Self {
        Self {
            base: GuardedCallback::new(),
            outer,
            polyfill_consumer,
            include_guarded_usages,
            skip_unguardable_nodes: false,
            function_cache: None,
            recording: Vec::new(),
            usage_log: Vec::new(),
            function_log: Vec::new(),
            color_dependent: 0,
            deferred: None,
            function_root: None,
        }
    }

    /// Passes a usage on to the consumer (Java calls `polyfillConsumer.accept`).
    fn accept(&mut self, compiler: &mut AbstractCompiler, usage: PolyfillUsage) {
        if !self.recording.is_empty() {
            self.usage_log.push(usage.clone());
        }
        (self.polyfill_consumer)(compiler, usage);
    }

    // port: PolyfillUsageFinder.Traverser#visitName
    fn visit_name(&mut self, traversal: &mut NodeTraversal<'_>, name_node: NodeId) {
        // Rust-only: the name is bloom-screened and looked up in place, copied only for a polyfill
        // (performance divergence).
        let outer = self.outer;
        let name_ref = name_node.get_string_ref(traversal);
        if !outer.polyfills.statics_bloom.may_contain(name_ref) {
            return;
        }
        let Some(entry) = outer.polyfills.statics.get(name_ref) else {
            // no polyfill exists for this name
            return;
        };
        let name = name_node.get_string(traversal);

        if outer.is_polyfill_visible_in_scope(traversal, &name)
            && self
                .include_guarded_usages
                .should_include(self.base.is_guarded(name.clone()))
        {
            self.accept(
                traversal.get_compiler(),
                PolyfillUsage::create_non_explicit(entry.polyfill.clone(), name_node, name),
            );
        }
    }

    // port: PolyfillUsageFinder.Traverser#visitGetPropChain
    fn visit_get_prop_chain(&mut self, traversal: &mut NodeTraversal<'_>, get_prop_node: NodeId) {
        if !self
            .outer
            .polyfills
            .getprop_bloom
            .may_contain(get_prop_node.get_string_ref(traversal))
        {
            return;
        }
        // First see if we have a usage that matches a full static polyfill name.
        // e.g. `Array.from` or `globalThis.Promise.allSettled`
        let static_polyfill_usage = self
            .outer
            .maybe_create_static_polyfill_usage_for_get_prop_chain(traversal, get_prop_node);
        if let Some(static_polyfill_usage) = static_polyfill_usage {
            if self
                .include_guarded_usages
                .should_include(self.is_guarded(static_polyfill_usage.name().clone()))
            {
                self.accept(traversal.get_compiler(), static_polyfill_usage);
            }
        } else {
            // We don't have a static polyfill usage, but this could still be a reference to one of
            // several possible method polyfills.
            // e.g. `obj.includes(x)` could be a usage of `Array.prototype.includes` or
            // `String.prototype.includes`.
            let outer = self.outer;
            let Some(methods) = outer
                .polyfills
                .methods
                .get(get_prop_node.get_string_ref(traversal))
            else {
                return;
            };
            if self
                .include_guarded_usages
                .should_include(self.base.is_guarded(methods.guard_name.clone()))
            {
                let property_name = get_prop_node.get_string(traversal);
                for polyfill in &methods.definitions {
                    // The iterator test only applies to the exact owner "Iterator".
                    if outer.disambiguate_properties && polyfill.is_iterator_prototype {
                        self.color_dependent = self.recording.len();
                        if outer.is_disjoint_from_iterator(
                            traversal,
                            get_prop_node,
                            Some("Iterator"),
                        ) {
                            continue;
                        }
                    }
                    self.accept(
                        traversal.get_compiler(),
                        PolyfillUsage::create_non_explicit(
                            polyfill.clone(),
                            get_prop_node,
                            property_name.clone(),
                        ),
                    );
                }
            }
        }
    }
}

impl GuardedCallbackSubclass for Traverser<'_, '_> {
    type Resource = JsString;

    fn guarded_callback(&mut self) -> &mut GuardedCallback<JsString> {
        &mut self.base
    }

    // port: PolyfillUsageFinder.Traverser#visitGuarded
    fn visit_guarded(
        &mut self,
        traversal: &mut NodeTraversal<'_>,
        node: NodeId,
        _parent: Option<NodeId>,
    ) {
        if self.skip_unguardable_nodes && !self.base.can_guard_any_resource() {
            return;
        }
        match node.get_token(traversal) {
            Token::NAME => self.visit_name(traversal, node),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => self.visit_get_prop_chain(traversal, node),
            _ => {
                // nothing to do
            }
        }
    }

    fn enter_function(
        &mut self,
        traversal: &mut NodeTraversal<'_>,
        function: NodeId,
        isolated: bool,
    ) -> bool {
        let Some(cache) = self.function_cache else {
            return false;
        };
        let compiler = traversal.get_compiler();
        let stamp = SyntacticScopeCache::subtree_stamp(compiler, function);
        if !self.recording.is_empty() {
            self.function_log.push((function, stamp));
        }
        if !isolated {
            return false;
        }
        let kept = cache(compiler)
            .functions
            .get(&function)
            .filter(|kept| kept.stamp == stamp)
            .map(|kept| (kept.nested.clone(), kept.usages.clone()));
        if let Some((nested, usages)) = kept
            && nested.iter().all(|&(nested_function, nested_stamp)| {
                SyntacticScopeCache::cached_subtree_stamp(compiler, nested_function) == nested_stamp
            })
        {
            if !self.recording.is_empty() {
                self.function_log.extend_from_slice(&nested);
            }
            for usage in usages.iter() {
                self.accept(compiler, usage.clone());
            }
            return true;
        }
        if self.recording.is_empty()
            && self.function_root != Some(function)
            && let Some(deferred) = &mut self.deferred
        {
            deferred.insert(function);
            return true;
        }
        self.recording
            .push((function, self.usage_log.len(), self.function_log.len()));
        false
    }

    fn is_function_root(&self, function: NodeId) -> bool {
        self.function_root == Some(function)
    }

    fn exit_function(&mut self, traversal: &mut NodeTraversal<'_>, function: NodeId) {
        let Some(cache) = self.function_cache else {
            return;
        };
        if self.recording.last().is_none_or(|&(f, _, _)| f != function) {
            return;
        }
        let (_, usage_start, function_start) = self.recording.pop().unwrap();
        let compiler = traversal.get_compiler();
        if self.color_dependent > self.recording.len() {
            // This function and the ones around it stay out of the cache.
            self.color_dependent = self.recording.len();
            cache(compiler).functions.swap_remove(&function);
        } else {
            let kept = GuardedFunctionUsages {
                stamp: SyntacticScopeCache::cached_subtree_stamp(compiler, function),
                nested: self.function_log[function_start..].into(),
                usages: self.usage_log[usage_start..].into(),
            };
            cache(compiler).functions.insert(function, kept);
        }
        if self.recording.is_empty() {
            self.usage_log.clear();
            self.function_log.clear();
        }
    }
}

// port: PolyfillUsageFinder#findGlobalPrefix
fn find_global_prefix(qualified_name: &JsString) -> Option<&'static str> {
    GLOBAL_NAMES
        .into_iter()
        .find(|&global| qualified_name.starts_with(global))
}

// port: PolyfillUsageFinder#GLOBAL_NAMES
const GLOBAL_NAMES: [&str; 4] = ["goog.global.", "window.", "goog$global.", "globalThis."];

// port: PolyfillUsageFinder#STANDARD_COLLECTION_IDS
const STANDARD_COLLECTION_IDS: [ColorId; 14] = [
    standard_colors::ARRAY_ID,
    standard_colors::ARRAY_PROTOTYPE_ID,
    standard_colors::READONLY_ARRAY_ID,
    standard_colors::READONLY_ARRAY_PROTOTYPE_ID,
    standard_colors::I_TEMPLATE_ARRAY_ID,
    standard_colors::I_TEMPLATE_ARRAY_PROTOTYPE_ID,
    standard_colors::MAP_ID,
    standard_colors::MAP_PROTOTYPE_ID,
    standard_colors::READONLY_MAP_ID,
    standard_colors::READONLY_MAP_PROTOTYPE_ID,
    standard_colors::SET_ID,
    standard_colors::SET_PROTOTYPE_ID,
    standard_colors::READONLY_SET_ID,
    standard_colors::READONLY_SET_PROTOTYPE_ID,
];

impl PolyfillUsageFinder {
    // port: PolyfillUsageFinder#isDisjointFromIterator(Node,String)
    pub fn is_disjoint_from_iterator(
        &self,
        ast: &Ast,
        get_prop_node: NodeId,
        owner_name: Option<&str>,
    ) -> bool {
        // Currently only checks "Iterator" because ES2025 Iterator helper methods (forEach, reduce,
        // toArray) collide with very common Array/Collection method names, causing significant
        // binary size regressions when polyfills cannot be pruned.
        if owner_name != Some("Iterator") {
            return false;
        }
        // Registry can be null in three supported scenarios:
        // 1. Transpile only builds.
        // 2. Monolithic builds without type checking.
        // 3. Precompiled .typedast (stage 2) builds with type-based optimizations disabled.
        if self.registry.is_none() {
            return false;
        }
        let receiver_node = get_prop_node.get_first_child(ast).unwrap();
        let Some(receiver_color) = receiver_node
            .has_color(ast)
            .then(|| receiver_node.get_color(ast))
            .flatten()
        else {
            return false;
        };
        self.is_disjoint_from_iterator_color(&receiver_color)
    }

    // port: PolyfillUsageFinder#isDisjointFromIterator(Color)
    pub fn is_disjoint_from_iterator_color(&self, receiver: &Color) -> bool {
        let mut cache = self.iterator_disjoint_cache.borrow_mut();
        let mut seen = self.has_in_supertypes_list_seen_set.borrow_mut();
        is_disjoint_from_iterator_color_cached(
            self.registry.as_ref().unwrap(),
            receiver,
            &mut cache,
            &mut seen,
        )
    }
}

/// Rust-only (performance divergence): shared `ColorId`-memoized implementation of
/// `is_disjoint_from_iterator_color` usable both from `PolyfillUsageFinder` and from parallel
/// worker threads.
fn is_disjoint_from_iterator_color_cached(
    registry: &ColorRegistry,
    receiver: &Color,
    cache: &mut LookupMap<ColorId, bool>,
    seen: &mut Vec<Color>,
) -> bool {
    if receiver.is_union() {
        for alt in receiver.get_union_elements() {
            if !is_disjoint_from_iterator_color_cached(registry, alt, cache, seen) {
                return false;
            }
        }
        return true;
    }
    let id = receiver.get_id();
    if let Some(&cached) = cache.get(&id) {
        return cached;
    }
    let iterator_color = registry.get(standard_colors::ITERATOR_ID);
    let result = if *receiver == iterator_color {
        false
    } else if receiver.is_primitive() {
        true
    } else if receiver.is_invalidating() && !STANDARD_COLLECTION_IDS.contains(&id) {
        false
    } else {
        !has_in_supertypes_list(registry, receiver, &iterator_color, seen)
            && !has_in_supertypes_list(registry, &iterator_color, receiver, seen)
    };
    cache.insert(id, result);
    result
}

// port: PolyfillUsageFinder#hasInSupertypesList
fn has_in_supertypes_list(
    registry: &ColorRegistry,
    sub_ctor: &Color,
    super_ctor: &Color,
    seen: &mut Vec<Color>,
) -> bool {
    if seen.contains(sub_ctor) {
        return false;
    }
    seen.push(sub_ctor.clone());
    let result = (|| {
        if sub_ctor == super_ctor {
            return true;
        }
        for immediate_supertype in registry.get_disambiguation_supertypes(sub_ctor) {
            if immediate_supertype.is_union() {
                for alt in immediate_supertype.get_union_elements() {
                    if has_in_supertypes_list(registry, alt, super_ctor, seen) {
                        return true;
                    }
                }
            } else if has_in_supertypes_list(registry, immediate_supertype, super_ctor, seen) {
                return true;
            }
        }
        false
    })();
    seen.pop();
    result
}

/// Rust-only: returns all `SCRIPT` children of `root`, or `None` if `root` has any non-script child.
fn collect_script_children(ast: &Ast, root: NodeId) -> Option<Vec<NodeId>> {
    let mut scripts = Vec::new();
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        if !c.is_script(ast) {
            return None;
        }
        scripts.push(c);
        child = c.get_next(ast);
    }
    Some(scripts)
}

/// Rust-only (performance divergence): mirror of `GuardedCallback::Context` for direct `&Ast`
/// scanning on worker threads.
#[derive(Clone, Copy)]
struct FastGuardContext {
    conditional: Option<NodeId>,
    safe: bool,
    linked: usize,
}

impl FastGuardContext {
    const EMPTY: Self = Self {
        conditional: None,
        safe: false,
        linked: 0,
    };

    #[inline]
    fn link(self, depth: usize, new_conditional: NodeId, new_safe: bool) -> Self {
        Self {
            conditional: Some(new_conditional),
            safe: new_safe,
            linked: if self.conditional.is_some() { depth } else { 0 },
        }
    }

    #[inline]
    fn propagate(self, safe: bool) -> Self {
        Self { safe, ..self }
    }

    #[inline]
    fn descend(
        self,
        depth: usize,
        ast: &Ast,
        cc: &dyn CodingConvention,
        parent: NodeId,
        child: NodeId,
    ) -> Self {
        let first = Some(child) == parent.get_first_child(ast);
        match parent.get_token(ast) {
            Token::CAST => self,
            Token::COMMA => {
                if Some(child) == parent.get_last_child(ast) {
                    self
                } else {
                    self.propagate(true)
                }
            }
            Token::AND => {
                if first {
                    self.link(depth, parent, true)
                } else {
                    self
                }
            }
            Token::OR | Token::COALESCE => {
                if first {
                    self.link(depth, parent, false)
                } else {
                    self
                }
            }
            Token::HOOK => {
                if first {
                    self.link(depth, parent, true)
                } else {
                    self
                }
            }
            Token::IF => {
                if first {
                    self.link(depth, parent, true)
                } else {
                    Self::EMPTY
                }
            }
            Token::INSTANCEOF | Token::ASSIGN => self.propagate(first),
            Token::TYPEOF | Token::NOT | Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
                self.propagate(true)
            }
            Token::CALL => self.propagate(!first && is_property_test_function_ast(ast, cc, parent)),
            Token::ROOT => Self::EMPTY,
            Token::OPTCHAIN_CALL | Token::OPTCHAIN_GETELEM | Token::OPTCHAIN_GETPROP => {
                if first {
                    self.link(depth, parent, parent.is_optional_chain_start(ast))
                } else {
                    self.propagate(false)
                }
            }
            _ => {
                if NodeUtil::is_statement(ast, parent) {
                    Self::EMPTY
                } else {
                    self.propagate(false)
                }
            }
        }
    }
}

#[inline]
fn is_property_test_function_ast(ast: &Ast, cc: &dyn CodingConvention, n: NodeId) -> bool {
    if cc.is_property_test_function(ast, n) {
        return true;
    }
    let target = n.get_first_child(ast).expect("call target");
    if target.is_name(ast) {
        let name = target.get_string_ref(ast);
        return name == "String" || name == "Boolean";
    }
    false
}

#[inline]
fn can_have_guards(tok: Token) -> bool {
    matches!(
        tok,
        Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::HOOK
            | Token::IF
            | Token::BLOCK
            | Token::SCRIPT
            | Token::OPTCHAIN_CALL
            | Token::OPTCHAIN_GETELEM
            | Token::OPTCHAIN_GETPROP
    )
}

/// Whether `promote_abrupt_returns` can pass on guards of the IF that `n` is a branch of, or in the
/// branch of, although no name of a polyfill is in `n`.
#[inline]
fn may_promote_guards(ast: &Ast, n: NodeId) -> bool {
    matches!(
        n.get_token(ast),
        Token::RETURN | Token::THROW | Token::BLOCK
    )
}

struct ScriptScanResult {
    usages: Vec<PolyfillUsage>,
    global_declared_roots: Vec<JsString>,
    local_declared_roots: LookupSet<JsString>,
    non_explicit_static_roots: Vec<JsString>,
}

impl ScriptScanResult {
    fn has_local_shadow_collision(&self) -> bool {
        !self.local_declared_roots.is_empty()
            && self
                .non_explicit_static_roots
                .iter()
                .any(|r| self.local_declared_roots.contains(r))
    }
}

/// Rust-only (performance divergence): direct read-only `&Ast` scanner for a single `SCRIPT`
/// equivalent to `NodeTraversal` + `GuardedCallback` + `Traverser(Guard::ONLY_UNGUARDED)`, using
/// dense `u32` guard IDs, `LookupMap`, and `Bloom256` filters.
struct FastGuardedScanner<'a> {
    polyfills: &'a Polyfills,
    registry: &'a Option<Arc<ColorRegistry>>,
    disambiguate_properties: bool,
    is_normalized: bool,
    registered_guards: LookupMap<NodeId, Vec<u32>>,
    guarded_counts: Vec<u32>,
    installed_guards: LookupMap<NodeId, Vec<u32>>,
    context_stack: Vec<FastGuardContext>,
    usages: Vec<PolyfillUsage>,
    global_declared_roots: Vec<JsString>,
    local_declared_roots: LookupSet<JsString>,
    non_explicit_static_roots: Vec<JsString>,
    fn_or_module_depth: usize,
    iterator_disjoint_cache: LookupMap<ColorId, bool>,
    seen_colors: Vec<Color>,
    /// The nodes that a name or property of a polyfill is in. Only such a name is a usage, makes a
    /// guard or shadows a polyfill, so that the scan passes over everything else, but for what
    /// `may_promote_guards`.
    marks: PathMarks,
}

impl<'a> FastGuardedScanner<'a> {
    fn new(
        polyfills: &'a Polyfills,
        registry: &'a Option<Arc<ColorRegistry>>,
        disambiguate_properties: bool,
        is_normalized: bool,
        marks: PathMarks,
    ) -> Self {
        Self {
            polyfills,
            registry,
            disambiguate_properties,
            is_normalized,
            marks,
            registered_guards: LookupMap::new(),
            guarded_counts: vec![0; polyfills.num_guard_ids],
            installed_guards: LookupMap::new(),
            context_stack: Vec::with_capacity(64),
            usages: Vec::new(),
            global_declared_roots: Vec::new(),
            local_declared_roots: LookupSet::default(),
            non_explicit_static_roots: Vec::new(),
            fn_or_module_depth: 0,
            iterator_disjoint_cache: LookupMap::new(),
            seen_colors: Vec::new(),
        }
    }

    fn into_result(self) -> (ScriptScanResult, PathMarks) {
        let result = ScriptScanResult {
            usages: self.usages,
            global_declared_roots: self.global_declared_roots,
            local_declared_roots: self.local_declared_roots,
            non_explicit_static_roots: self.non_explicit_static_roots,
        };
        (result, self.marks)
    }

    /// Marks the paths to the names that `visit_name_with_ctx`, `visit_get_prop_chain_with_ctx` and
    /// `record_declared_name` do anything for.
    fn mark_names_of_polyfills(&mut self, ast: &Ast, script: NodeId) {
        static NAMES: TokenSet = TokenSet::of(&[
            Token::NAME,
            Token::IMPORT_STAR,
            Token::GETPROP,
            Token::OPTCHAIN_GETPROP,
        ]);
        let polyfills = self.polyfills;
        self.marks.restart(ast);
        self.marks.mark(script);
        script.skim_subtree(ast, &NAMES, |n, token| {
            let name = n.get_string_ref(ast);
            let is_polyfill_name = if matches!(token, Token::GETPROP | Token::OPTCHAIN_GETPROP) {
                polyfills.getprop_bloom.may_contain(name)
                    && (polyfills.suffixes.contains(name) || polyfills.methods.contains_key(name))
            } else {
                polyfills.statics_bloom.may_contain(name) && polyfills.statics.contains_key(name)
                    || !self.is_normalized
                        && polyfills.roots_bloom.may_contain(name)
                        && polyfills.roots.contains(name)
            };
            if is_polyfill_name {
                self.marks.mark_path(ast, n);
            }
            true
        });
    }

    /// Whether the scan has nothing to do at `n` and below it.
    #[inline]
    fn can_skip(&self, ast: &Ast, n: NodeId) -> bool {
        !self.marks.contains(n) && (self.installed_guards.is_empty() || !may_promote_guards(ast, n))
    }

    fn scan_script(&mut self, ast: &Ast, cc: &dyn CodingConvention, script: NodeId) {
        self.mark_names_of_polyfills(ast, script);
        // Mirror `NodeTraversal` starting at `ROOT` and descending into `script`:
        // `ROOT` pushes `EMPTY`, then `script` (whose parent is `ROOT`) pushes `EMPTY`.
        self.context_stack.push(FastGuardContext::EMPTY);
        let root_parent = script.get_parent(ast);
        self.walk_node_with_ctx(ast, cc, script, root_parent, FastGuardContext::EMPTY);
        self.context_stack.pop();
    }

    fn record_declared_name(&mut self, name: &JsString) {
        if self.polyfills.roots_bloom.may_contain(name) && self.polyfills.roots.contains(name) {
            if self.fn_or_module_depth == 0 {
                self.global_declared_roots.push(name.clone());
            } else {
                self.local_declared_roots.insert(name.clone());
            }
        }
    }

    fn record_declarations_at(&mut self, ast: &Ast, n: NodeId, tok: Token) {
        match tok {
            Token::VAR
            | Token::LET
            | Token::CONST
            | Token::IMPORT
            | Token::CATCH
            | Token::PARAM_LIST => {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                    if lhs.is_name(ast) || lhs.is_import_star(ast) {
                        self.record_declared_name(lhs.get_string_ref(ast));
                    }
                });
            }
            Token::FUNCTION | Token::CLASS => {
                if let Some(first) = n.get_first_child(ast)
                    && first.is_name(ast)
                {
                    let name = first.get_string_ref(ast);
                    if !name.is_empty() {
                        self.record_declared_name(name);
                    }
                }
            }
            _ => {}
        }
    }

    #[inline]
    fn is_guarded_with_ctx(&mut self, guard_id: u32, mut context: FastGuardContext) -> bool {
        if self.guarded_counts[guard_id as usize] > 0 {
            return true;
        }
        if !context.safe {
            return false;
        }
        while let Some(conditional) = context.conditional {
            let entry = self.registered_guards.entry(conditional).or_default();
            if !entry.contains(&guard_id) {
                entry.push(guard_id);
            }
            if context.linked == 0 {
                break;
            }
            context = self.context_stack[context.linked - 1];
        }
        true
    }

    fn promote_abrupt_returns(&mut self, ast: &Ast, mut parent: NodeId) {
        if parent.is_block(ast) {
            parent = parent.get_parent(ast).expect("block parent");
        }
        if parent.is_if(ast)
            && let Some(installed) = self.installed_guards.get(&parent).cloned()
        {
            let grandparent = parent.get_parent(ast).expect("if parent");
            if grandparent.is_block(ast) || grandparent.is_script(ast) {
                let registered = self.registered_guards.entry(grandparent).or_default();
                for res in installed {
                    if !registered.contains(&res) {
                        registered.push(res);
                    }
                }
            }
        }
    }

    /// Rust-only (performance divergence): computes child `FastGuardContext` once per parent
    /// (avoiding repeated `get_token`/`get_first_child`/`is_statement`/`is_property_test_function`
    /// lookups per child) and handles leaf children (>50% of AST) inline without pushing/popping
    /// `context_stack` or recursing.
    fn walk_node_with_ctx(
        &mut self,
        ast: &Ast,
        cc: &dyn CodingConvention,
        n: NodeId,
        parent: Option<NodeId>,
        ctx: FastGuardContext,
    ) {
        self.context_stack.push(ctx);
        let tok = n.get_token(ast);

        if !self.is_normalized {
            self.record_declarations_at(ast, n, tok);
        }

        let depth = self.context_stack.len();

        // Recurse on children in exact `NodeTraversal` order (`handle_class` /
        // `handle_class_members` visit `extends` before `class_name`, and computed class
        // member keys before all member bodies).
        match tok {
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                let is_class_expr = NodeUtil::is_class_expression(ast, n);
                let child_ctx = if ctx.conditional.is_none() || NodeUtil::is_statement(ast, n) {
                    FastGuardContext::EMPTY
                } else {
                    ctx.propagate(false)
                };
                self.walk_node_with_ctx(ast, cc, extends_clause, Some(n), child_ctx);
                if !is_class_expr {
                    self.walk_node_with_ctx(ast, cc, class_name, Some(n), child_ctx);
                }
                if !self.is_normalized {
                    self.fn_or_module_depth += 1;
                }
                if is_class_expr {
                    self.walk_node_with_ctx(ast, cc, class_name, Some(n), child_ctx);
                }
                self.walk_node_with_ctx(ast, cc, body, Some(n), child_ctx);
                if !self.is_normalized {
                    self.fn_or_module_depth -= 1;
                }
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if self.can_skip(ast, c) {
                        child = c.get_next(ast);
                        continue;
                    }
                    let c_tok = c.get_token(ast);
                    if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                        let key = c.get_first_child(ast).unwrap();
                        let key_ctx = ctx.descend(depth, ast, cc, c, key);
                        self.walk_node_with_ctx(ast, cc, key, Some(c), key_ctx);
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if self.can_skip(ast, c) {
                        child = c.get_next(ast);
                        continue;
                    }
                    let c_tok = c.get_token(ast);
                    if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                        let c_ctx = ctx.descend(depth, ast, cc, n, c);
                        self.context_stack.push(c_ctx);
                        if c_tok == Token::COMPUTED_PROP || c.has_two_children(ast) {
                            let val = c.get_last_child(ast).unwrap();
                            let val_ctx = c_ctx.descend(self.context_stack.len(), ast, cc, c, val);
                            self.walk_node_with_ctx(ast, cc, val, Some(c), val_ctx);
                        }
                        self.context_stack.pop();
                    } else {
                        let c_ctx = ctx.descend(depth, ast, cc, n, c);
                        self.walk_node_with_ctx(ast, cc, c, Some(n), c_ctx);
                    }
                    child = c.get_next(ast);
                }
            }
            _ => {
                if let Some(first) = n.get_first_child(ast) {
                    let enters_local_container =
                        matches!(tok, Token::FUNCTION | Token::MODULE_BODY);
                    if !self.is_normalized && enters_local_container {
                        self.fn_or_module_depth += 1;
                    }
                    let (first_ctx, rest_ctx) = match tok {
                        Token::CAST => (ctx, ctx),
                        Token::COMMA => (ctx.propagate(true), ctx.propagate(true)),
                        Token::AND | Token::HOOK => (ctx.link(depth, n, true), ctx),
                        Token::OR | Token::COALESCE => (ctx.link(depth, n, false), ctx),
                        Token::IF => (ctx.link(depth, n, true), FastGuardContext::EMPTY),
                        Token::INSTANCEOF | Token::ASSIGN => {
                            (ctx.propagate(true), ctx.propagate(false))
                        }
                        Token::TYPEOF
                        | Token::NOT
                        | Token::EQ
                        | Token::NE
                        | Token::SHEQ
                        | Token::SHNE => {
                            let c = ctx.propagate(true);
                            (c, c)
                        }
                        Token::CALL => {
                            let first_c = ctx.propagate(false);
                            let rest_c = if first.get_next(ast).is_some() {
                                ctx.propagate(is_property_test_function_ast(ast, cc, n))
                            } else {
                                first_c
                            };
                            (first_c, rest_c)
                        }
                        Token::ROOT => (FastGuardContext::EMPTY, FastGuardContext::EMPTY),
                        Token::OPTCHAIN_CALL
                        | Token::OPTCHAIN_GETELEM
                        | Token::OPTCHAIN_GETPROP => (
                            ctx.link(depth, n, n.is_optional_chain_start(ast)),
                            ctx.propagate(false),
                        ),
                        _ => {
                            let c = if ctx.conditional.is_none() || NodeUtil::is_statement(ast, n) {
                                FastGuardContext::EMPTY
                            } else {
                                ctx.propagate(false)
                            };
                            (c, c)
                        }
                    };
                    let parent_can_have_guards = can_have_guards(tok);
                    let is_comma = tok == Token::COMMA;
                    let mut child = Some(first);
                    let mut is_first = true;
                    while let Some(c) = child {
                        let next = c.get_next(ast);
                        if parent_can_have_guards
                            && !self.registered_guards.is_empty()
                            && let Some(resources) = self.registered_guards.remove(&n)
                        {
                            let installed = self.installed_guards.entry(n).or_default();
                            for res in resources {
                                self.guarded_counts[res as usize] += 1;
                                installed.push(res);
                            }
                        }
                        if self.can_skip(ast, c) {
                            is_first = false;
                            child = next;
                            continue;
                        }
                        let c_ctx = if is_comma {
                            if next.is_none() {
                                ctx
                            } else {
                                ctx.propagate(true)
                            }
                        } else if is_first {
                            first_ctx
                        } else {
                            rest_ctx
                        };
                        is_first = false;
                        if c.get_first_child(ast).is_none() {
                            match c.get_token(ast) {
                                Token::NAME => self.visit_name_with_ctx(ast, c, c_ctx),
                                Token::RETURN | Token::THROW => {
                                    self.promote_abrupt_returns(ast, n);
                                }
                                _ => {}
                            }
                        } else {
                            self.walk_node_with_ctx(ast, cc, c, Some(n), c_ctx);
                        }
                        child = next;
                    }
                    if !self.is_normalized && enters_local_container {
                        self.fn_or_module_depth -= 1;
                    }
                    // Exit guard scope (mirrors `GuardedCallback::visit_before_guarded`).
                    if parent_can_have_guards
                        && !self.installed_guards.is_empty()
                        && parent.is_some()
                        && let Some(installed) = self.installed_guards.remove(&n)
                    {
                        for res in installed {
                            // Exact mirror of Java `Multiset#removeAll`: clears all counts for `res`.
                            self.guarded_counts[res as usize] = 0;
                        }
                    }
                }
            }
        }

        // Visit guarded + abrupt return promotion.
        match tok {
            Token::NAME => self.visit_name_with_ctx(ast, n, ctx),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                self.visit_get_prop_chain_with_ctx(ast, n, ctx);
            }
            Token::RETURN | Token::THROW => {
                self.promote_abrupt_returns(ast, parent.expect("abrupt node has a parent"));
            }
            _ => {}
        }

        self.context_stack.pop();
    }

    #[inline]
    fn visit_name_with_ctx(&mut self, ast: &Ast, name_node: NodeId, ctx: FastGuardContext) {
        let name_ref = name_node.get_string_ref(ast);
        if !self.polyfills.statics_bloom.may_contain(name_ref) {
            return;
        }
        let Some(entry) = self.polyfills.statics.get(name_ref) else {
            return;
        };
        if !self.is_normalized {
            self.non_explicit_static_roots.push(name_ref.clone());
        }
        if !self.is_guarded_with_ctx(entry.guard_id, ctx) {
            self.usages.push(PolyfillUsage::create_non_explicit(
                entry.polyfill.clone(),
                name_node,
                name_node.get_string(ast),
            ));
        }
    }

    fn visit_get_prop_chain_with_ctx(
        &mut self,
        ast: &Ast,
        get_prop_node: NodeId,
        ctx: FastGuardContext,
    ) {
        let prop_name = get_prop_node.get_string_ref(ast);
        if !self.polyfills.getprop_bloom.may_contain(prop_name) {
            return;
        }
        // Static polyfill chain check.
        if self.polyfills.suffixes_bloom.may_contain(prop_name)
            && self.polyfills.suffixes.contains(prop_name)
            && let Some((usage, guard_id, non_explicit_root)) =
                self.maybe_static_get_prop_chain(ast, get_prop_node)
        {
            if !self.is_normalized
                && let Some(root_name) = non_explicit_root
            {
                self.non_explicit_static_roots.push(root_name);
            }
            if !self.is_guarded_with_ctx(guard_id, ctx) {
                self.usages.push(usage);
            }
            return;
        }
        // Method polyfill check.
        let Some(methods) = self.polyfills.methods.get(prop_name) else {
            return;
        };
        if !self.is_guarded_with_ctx(methods.guard_id, ctx) {
            let property_name = get_prop_node.get_string(ast);
            for polyfill in &methods.definitions {
                let receiver_node = get_prop_node.get_first_child(ast).unwrap();
                if self.disambiguate_properties
                    && polyfill.is_iterator_prototype
                    && let Some(registry) = self.registry
                    && receiver_node.has_color(ast)
                    && let Some(receiver_color) = receiver_node.get_color_ref(ast)
                    && is_disjoint_from_iterator_color_cached(
                        registry,
                        receiver_color,
                        &mut self.iterator_disjoint_cache,
                        &mut self.seen_colors,
                    )
                {
                    continue;
                }
                self.usages.push(PolyfillUsage::create_non_explicit(
                    polyfill.clone(),
                    get_prop_node,
                    property_name.clone(),
                ));
            }
        }
    }

    fn maybe_static_get_prop_chain(
        &self,
        ast: &Ast,
        get_prop_node: NodeId,
    ) -> Option<(PolyfillUsage, u32, Option<JsString>)> {
        let mut owner_node = get_prop_node.get_first_child(ast).expect("getprop owner");
        while owner_node.is_get_prop(ast) || owner_node.is_opt_chain_get_prop(ast) {
            owner_node = owner_node.get_first_child(ast).expect("getprop owner");
        }
        if !owner_node.is_name(ast) {
            return None;
        }
        let root_name = owner_node.get_string_ref(ast);
        if (!self.polyfills.roots_bloom.may_contain(root_name)
            || !self.polyfills.roots.contains(root_name))
            && !root_name.as_units().contains(&u16::from(b'.'))
        {
            return None;
        }
        let root_name = root_name.clone();
        let mut components = VecDeque::new();
        let mut part = get_prop_node;
        while part != owner_node {
            components.push_front(part.get_string(ast));
            part = part.get_first_child(ast).expect("getprop owner");
        }
        components.push_front(root_name.clone());
        let full_name = join_dot(&components);
        if let Some(global_prefix) = find_global_prefix(&full_name) {
            let entry = self
                .polyfills
                .statics
                .get(&full_name.substring_from(global_prefix.len()))?;
            Some((
                PolyfillUsage::create_explicit(
                    entry.polyfill.clone(),
                    get_prop_node,
                    entry.polyfill.native_symbol.clone(),
                ),
                entry.guard_id,
                None,
            ))
        } else {
            let entry = self.polyfills.statics.get(&full_name)?;
            Some((
                PolyfillUsage::create_non_explicit(
                    entry.polyfill.clone(),
                    get_prop_node,
                    entry.polyfill.native_symbol.clone(),
                ),
                entry.guard_id,
                Some(root_name),
            ))
        }
    }
}

#[cfg(test)]
mod prototype_prefix_tests {
    use super::*;

    #[test]
    fn prefix_is_removed_as_the_regular_expression_removes_it() {
        let pattern = Pattern::compile(".*\\.prototype\\.");
        for symbol in [
            "Array.prototype.at",
            "a.b.prototype.c.d",
            "A.prototype.prototype.x",
            "A.prototype.x.prototype.y",
            "A.prototype.",
            ".prototype.a",
            "a\rB.prototype.c",
            "A.prototype.b\rC.prototype.d",
            "a\u{2028}B.prototype.c",
            "\u{e9}.prototype.\u{1f600}",
        ] {
            assert_eq!(
                without_prototype_prefix(symbol),
                pattern.matcher(symbol).replace_all(""),
                "{symbol:?}"
            );
        }
    }
}
