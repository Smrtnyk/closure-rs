/*
 * Copyright 2026 The closure-rs Authors.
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

//! Built-in externs and their build-generated parser snapshots.
use super::{bundled_script::NodeTable, *};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastExternLoadMode {
    On,
    Off,
    Verify,
}

fn fast_extern_load_mode() -> FastExternLoadMode {
    static MODE: OnceLock<FastExternLoadMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        match std::env::var("CLOSURE_RS_FAST_EXTERN_LOAD")
            .ok()
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("off" | "0" | "false") => FastExternLoadMode::Off,
            Some("verify") => FastExternLoadMode::Verify,
            _ => FastExternLoadMode::On,
        }
    })
}

static FAST_EXTERN_BUNDLE_BYTES: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/bundled_externs_fast.bin"));

static FAST_EXTERN_BUNDLE: OnceLock<closure_parsing::extern_snapshot::FastExternBundle> =
    OnceLock::new();

/// Rust-only (performance divergence): makes the table of the bundled externs' strings, for
/// `head_start`.
pub(crate) fn prepare_tables() {
    fast_extern_bundle();
}

/// Rust-only (performance divergence): reads the bundled externs' JSDoc infos, for `head_start`.
pub(crate) fn read_ahead() {
    if fast_extern_load_mode() != FastExternLoadMode::Off {
        fast_extern_bundle().read_ahead();
    }
}

/// Rust-only (performance divergence): interns the names that Normalize gives the parameters of the
/// bundled externs, for `head_start`.
pub(crate) fn prepare_parameter_names() {
    RENAMED_PARAMS.prepare();
}

fn fast_extern_bundle() -> &'static closure_parsing::extern_snapshot::FastExternBundle {
    FAST_EXTERN_BUNDLE.get_or_init(parse_fast_extern_bundle)
}

fn parse_fast_extern_bundle() -> closure_parsing::extern_snapshot::FastExternBundle {
    closure_parsing::extern_snapshot::FastExternBundle::parse(
        FAST_EXTERN_BUNDLE_BYTES,
        &include!(concat!(env!("OUT_DIR"), "/bundled_extern_fast_names.rs")),
    )
}

impl bundled_script::BundledScript {
    /// Rust-only (performance divergence): a loaded bundle already holds the interned
    /// spellings. Do not initialize the bundle for a legacy snapshot.
    pub(crate) fn property_names(&self) -> impl ExactSizeIterator<Item = JsString> {
        let cached = self.property_ids.zip(FAST_EXTERN_BUNDLE.get());
        self.properties
            .iter()
            .enumerate()
            .map(move |(i, &text)| match cached {
                Some((ids, bundle)) => bundle.interned_string(ids[i]).clone(),
                None => closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get(text),
            })
    }

    /// Rust-only (performance divergence): `extern_referenced_names` as strings of the pool.
    pub(crate) fn referenced_names(&self) -> Option<impl ExactSizeIterator<Item = JsString>> {
        let names = self.extern_referenced_names?;
        let cached = self
            .nodes
            .map(|nodes| nodes.reference_ids)
            .filter(|ids| ids.len() == names.len())
            .zip(FAST_EXTERN_BUNDLE.get());
        Some((0..names.len()).map(move |i| match cached {
            Some((ids, bundle)) => bundle.interned_string(ids[i]).clone(),
            None => closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get(names[i]),
        }))
    }
}

/// `CLOSURE_RS_EXTERN_NODE_TABLES=off` walks the bundled extern scripts instead of finding their
/// NAMEs by the positions the build recorded.
static NODE_TABLES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("CLOSURE_RS_EXTERN_NODE_TABLES").as_deref() != Ok("off")
});

pub(crate) static RENAMED_PARAMS: bundled_script::RenamedParams = {
    use bundled_script::RenamedParams;
    include!(concat!(env!("OUT_DIR"), "/bundled_renamed_params.rs"))
};

static DEFINITIONS: bundled_script::ScriptDefinitions = {
    use bundled_script::{Definitions, ScriptDefinitions};
    include!(concat!(env!("OUT_DIR"), "/bundled_definitions.rs"))
};

/// Rust-only (performance divergence): the NAMEs of a bundled script in this arena, by the
/// positions the build recorded (`NodeTable`).
#[derive(Clone, Copy)]
pub(crate) struct ScriptNames {
    table: &'static bundled_script::NodeTable,
    nodes: closure_rhino::node::ParsedNodes,
    bundle: &'static closure_parsing::extern_snapshot::FastExternBundle,
}

impl ScriptNames {
    /// The table of `script`, to be used while the inputs it depends on (the syntax and the names)
    /// are unchanged: `facts` is the record of such a script. `None` when the build made no table
    /// or the parse does not correspond to the build's.
    pub(crate) fn of(
        ast: &closure_rhino::node::Ast,
        script: closure_rhino::node::NodeId,
        facts: &'static bundled_script::BundledScript,
    ) -> Option<Self> {
        let table = facts.nodes?;
        // A snapshot in the older format does not load the bundle with the strings.
        let bundle = FAST_EXTERN_BUNDLE.get()?;
        if !*NODE_TABLES {
            return None;
        }
        Some(Self {
            table,
            nodes: ast.parsed_script_nodes(script, table.root, table.node_count)?,
            bundle,
        })
    }

    /// The names of the top-level declarations in order; the parent is the declaration.
    pub(crate) fn globals(self) -> impl ExactSizeIterator<Item = closure_rhino::node::NodeId> {
        self.table
            .globals
            .iter()
            .map(move |&at| self.nodes.node(at))
    }

    /// The parameters of all functions in traversal order, with the index of the name in
    /// `RENAMED_PARAMS`.
    pub(crate) fn params(
        self,
    ) -> impl ExactSizeIterator<Item = (closure_rhino::node::NodeId, u16)> {
        self.table
            .params
            .iter()
            .map(move |&(at, name)| (self.nodes.node(at), name))
    }

    /// The distinct names in the global scope, declarations included, without cloning `JsString`.
    pub(crate) fn reference_name_refs(self) -> impl ExactSizeIterator<Item = &'static JsString> {
        self.table
            .reference_ids
            .iter()
            .map(move |&id| self.bundle.interned_string(id))
    }

    /// The distinct names in the global scope, declarations included, with their NAMEs.
    pub(crate) fn references(
        self,
    ) -> impl ExactSizeIterator<
        Item = (
            &'static JsString,
            impl ExactSizeIterator<Item = closure_rhino::node::NodeId>,
        ),
    > {
        self.table
            .reference_ids
            .iter()
            .enumerate()
            .map(move |(i, &id)| {
                (
                    self.bundle.interned_string(id),
                    self.table
                        .positions(i)
                        .iter()
                        .map(move |&at| self.nodes.node(at)),
                )
            })
    }
}

/// Rust-only (performance divergence): where a set of bundled scripts defines a name or property
/// (`ScriptDefinitions`).
pub(crate) struct DefinitionFinder {
    scripts: Vec<Option<ScriptNames>>,
}

impl DefinitionFinder {
    pub(crate) fn new() -> Self {
        Self {
            scripts: vec![None; DEFINITIONS.scripts],
        }
    }

    /// How many properties the bundled scripts define.
    pub(crate) fn property_count() -> usize {
        DEFINITIONS.properties.ids.len()
    }

    /// Adds a script; false when the same file was added before.
    pub(crate) fn add(&mut self, script: ScriptNames) -> bool {
        let place = &mut self.scripts[usize::from(script.table.script)];
        let is_new = place.is_none();
        place.get_or_insert(script);
        is_new
    }

    pub(crate) fn scripts(&self) -> impl Iterator<Item = ScriptNames> {
        self.scripts.iter().copied().flatten()
    }

    /// The NAMEs that may define `name`, except parameters.
    pub(crate) fn names(
        &self,
        name: &JsString,
    ) -> impl Iterator<Item = closure_rhino::node::NodeId> {
        self.nodes(&DEFINITIONS.names, name)
    }

    /// The GETPROPs and object literal keys, quoted or not, that may define the property `name`.
    pub(crate) fn properties(
        &self,
        name: &JsString,
    ) -> impl Iterator<Item = closure_rhino::node::NodeId> {
        self.nodes(&DEFINITIONS.properties, name)
    }

    fn nodes(
        &self,
        definitions: &bundled_script::Definitions,
        name: &JsString,
    ) -> impl Iterator<Item = closure_rhino::node::NodeId> {
        FAST_EXTERN_BUNDLE
            .get()
            .map_or(&[][..], |bundle| {
                definitions.get(name, |id| bundle.interned_string(id))
            })
            .iter()
            .filter_map(|&(script, position)| {
                Some(self.scripts[usize::from(script)]?.nodes.node(position))
            })
    }
}

#[derive(Debug)]
pub(crate) struct BundledSource {
    bytes: &'static [u8],
    num_units: i32,
    num_lines: i32,
    text: OnceLock<JsString>,
}

impl BundledSource {
    pub(super) fn text(&self) -> &JsString {
        self.text
            .get_or_init(|| closure_resources::jar::decode_utf8(self.bytes).into())
    }

    pub(super) fn size(&self) -> (i32, i32) {
        (self.num_units, self.num_lines)
    }
}

impl SourceCode {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bundled(a), Self::Bundled(b)) if Arc::ptr_eq(a, b) => true,
            _ => self.as_text() == other.as_text(),
        }
    }
}

impl SourceFile {
    /// The source text and snapshot come from the same embedded resource. A user file with
    /// the same path never receives a snapshot.
    pub fn bundled_externs(env: closure_resources::compiler_options::Environment) -> Vec<Self> {
        use closure_resources::{
            abstract_command_line_runner::AbstractCommandLineRunner, compiler_options::Environment,
        };
        AbstractCommandLineRunner::get_builtin_externs(env)
            .into_iter()
            .map(|resource| {
                let name = resource.get_name();
                let sizes = if env == Environment::BROWSER {
                    include!(concat!(env!("OUT_DIR"), "/bundled_extern_sizes.rs"))
                } else {
                    None
                };
                let mut file = if let Some((num_units, num_lines)) = sizes {
                    let preloaded_code = SourceCode::Bundled(Arc::new(BundledSource {
                        bytes: resource.content,
                        num_units,
                        num_lines,
                        text: OnceLock::new(),
                    }));
                    Self::new(
                        CodeLoader::Preloaded { preloaded_code },
                        resource.path,
                        SourceKind::STRONG,
                    )
                } else {
                    Self::from_code(name, resource.get_code())
                };
                file.bundled_browser_extern = env == Environment::BROWSER;
                file
            })
            .collect()
    }

    /// Whether this file was made by `bundled_externs` for the browser environment. Its code is in
    /// memory from the start.
    pub(crate) fn is_bundled_browser_extern(&self) -> bool {
        self.bundled_browser_extern
    }

    fn is_original_bundled_extern(&self, code: Option<&SourceCode>) -> bool {
        if !self.bundled_browser_extern || !self.is_extern() {
            return false;
        }
        let state = self.state.lock().unwrap();
        let code = code.or(state.code.as_ref());
        !state.is_closure_unaware_code
            && matches!(&self.loader, CodeLoader::Preloaded { preloaded_code } if code.is_none_or(|code| preloaded_code.matches(code)))
    }

    pub(crate) fn bundled_dependency_info(
        &self,
        code: &SourceCode,
    ) -> Option<crate::deps::simple_dependency_info::SimpleDependencyInfo> {
        if !self.is_original_bundled_extern(Some(code)) {
            return None;
        }
        let name = self.get_name();
        let (externs, no_compile) =
            include!(concat!(env!("OUT_DIR"), "/bundled_extern_dependencies.rs"))?;
        Some(
            crate::deps::simple_dependency_info::SimpleDependencyInfo::builder(name, name)
                .set_has_externs_annotation(externs)
                .set_has_no_compile_annotation(no_compile)
                .build(),
        )
    }

    /// Rust-only (performance divergence): checks whether this bundled browser extern has a
    /// matching parser snapshot for `config` without loading or cloning its source text.
    pub(crate) fn has_bundled_extern_snapshot(
        &self,
        config: &closure_parsing::config::Config,
    ) -> bool {
        self.is_original_bundled_extern(None)
            && config == &*closure_parsing::extern_snapshot::CONFIG
            && self.bundled_node_count().is_some()
    }

    pub(crate) fn extern_snapshot(
        &self,
        config: &closure_parsing::config::Config,
        code: &SourceCode,
    ) -> Option<&'static [u8]> {
        if !self.is_original_bundled_extern(Some(code))
            || config != &*closure_parsing::extern_snapshot::CONFIG
        {
            return None;
        }
        let name = self.get_name();
        include!(concat!(env!("OUT_DIR"), "/bundled_externs.rs"))
    }

    pub(crate) fn fast_extern_load_enabled() -> bool {
        fast_extern_load_mode() != FastExternLoadMode::Off
    }

    pub(crate) fn fast_extern_load_verify() -> bool {
        fast_extern_load_mode() == FastExternLoadMode::Verify
    }

    pub(crate) fn fast_extern_index(
        &self,
        config: &closure_parsing::config::Config,
        code: &SourceCode,
    ) -> Option<u16> {
        if !self.is_original_bundled_extern(Some(code))
            || config != &*closure_parsing::extern_snapshot::CONFIG
        {
            return None;
        }
        let name = self.get_name();
        include!(concat!(env!("OUT_DIR"), "/bundled_extern_fast_indices.rs"))
    }

    pub(crate) fn load_fast_extern(
        index: u16,
        ast: &mut closure_rhino::node::Ast,
        file: Arc<dyn StaticSourceFile>,
        record_loaded_props: bool,
    ) -> closure_parsing::parser_runner::ParseResult {
        fast_extern_bundle().load(index, ast, file, record_loaded_props)
    }

    /// Rust-only (performance divergence): how many nodes the parse of this bundled extern makes
    /// (counted when its snapshot was made), for sizing the node arena before parsing
    /// (`SourceFile::estimated_node_count`).
    pub(crate) fn bundled_node_count(&self) -> Option<usize> {
        if !self.bundled_browser_extern {
            return None;
        }
        let name = self.get_name();
        include!(concat!(env!("OUT_DIR"), "/bundled_extern_node_counts.rs"))
    }

    /// Only consumed together with the watch registered when this exact embedded parse was loaded.
    pub(crate) fn bundled_script_summary(&self) -> Option<&'static bundled_script::BundledScript> {
        use bundled_script::BundledScript;
        let name = self.get_name();
        include!(concat!(env!("OUT_DIR"), "/bundled_script_summaries.rs"))
    }

    pub(crate) fn bundled_declarations(&self) -> Option<&'static [u8]> {
        // When the parser has released the cached source, the next read would retrieve
        // the original embedded resource. Avoid loading it just to make this check.
        if !self.is_original_bundled_extern(None) {
            return None;
        }
        let name = self.get_name();
        include!(concat!(env!("OUT_DIR"), "/bundled_extern_declarations.rs"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_parsing::{
        config::{JsDocParsing, StrictMode},
        extern_snapshot,
        parser_runner::ParserRunner,
    };
    use closure_resources::compiler_options::Environment;
    use closure_rhino::{
        error_reporter::AlwaysThrowsErrorReporter,
        fast_hash::IndexSet,
        node::{
            Ast, JsDocComparison, NodeId, RecursionMode, SideEffectComparison, SnapshotUse,
            TypeComparison,
        },
        token::Token,
    };

    #[test]
    fn bundled_property_ids_match_the_original_spellings_in_order() {
        super::fast_extern_bundle();
        let mut checked = 0;
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            if let Some(summary) = file.bundled_script_summary() {
                let names: Vec<_> = summary
                    .property_names()
                    .map(|name| name.to_string_lossy())
                    .collect();
                assert_eq!(names, summary.properties, "{}", file.get_name());
                if summary.property_ids.is_some() {
                    checked += names.len();
                }
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn bundled_dependencies_match_the_dependency_parser() {
        use crate::{
            black_hole_error_manager::BlackHoleErrorManager,
            deps::js_file_regex_parser::JsFileRegexParser, error_manager::ErrorManager,
        };
        let errors = Arc::new(Mutex::new(BlackHoleErrorManager::new()));
        let mut checked_es6 = false;
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            file.set_kind(SourceKind::EXTERN);
            let code = file.read_source().unwrap();
            if let Some(info) = file.bundled_dependency_info(&code) {
                let name = file.get_name();
                let expected = JsFileRegexParser::new(errors.clone())
                    .set_include_goog_base(true)
                    .parse_file(name, name, code.into_text());
                assert_eq!(info, expected, "{name}");
                checked_es6 |= name == "externs.zip//es6.js";
            }
        }
        assert!(checked_es6);
        let errors = errors.lock().unwrap();
        assert_eq!(
            (errors.get_error_count(), errors.get_warning_count()),
            (0, 0)
        );
    }

    #[test]
    fn snapshots_match_fresh_parses_of_bundled_externs() {
        let mut parsed = Ast::new();
        let mut loaded = Ast::new();
        // All 128 files append consecutively after a pre-existing node. This exercises local
        // ids, the first implicit template bound, and subsequent references to the singleton.
        parsed.new_node(Token::EMPTY);
        loaded.new_node(Token::EMPTY);
        let mut tested_type_transformations = false;
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            file.set_kind(SourceKind::EXTERN);
            let file = Arc::new(file);
            let code = file.read_source().unwrap();
            let Some(bytes) = file.extern_snapshot(&extern_snapshot::CONFIG, &code) else {
                // A future bundled file can require diagnostics or a source-only property.
                assert!(extern_snapshot::generate(file.clone(), code.into_text()).is_none());
                continue;
            };
            tested_type_transformations |= file.get_name() == "externs.zip//es6.js";
            let expected = ParserRunner::parse(
                &mut parsed,
                file.clone(),
                code.into_text(),
                &extern_snapshot::CONFIG,
                &mut AlwaysThrowsErrorReporter,
            );
            let actual = extern_snapshot::load(bytes, &mut loaded, file.clone());
            let root = expected.ast.unwrap();
            assert_eq!(Some(root), actual.ast);
            assert_eq!(expected.features, actual.features);
            assert_eq!(parsed.node_count(), loaded.node_count());
            assert_eq!(parsed.presence_summary(), loaded.presence_summary());
            assert!(
                root.is_equivalent_to_across_with_options(
                    &parsed,
                    &loaded,
                    root,
                    RecursionMode::DEEP,
                    TypeComparison::COMPARE,
                    JsDocComparison::COMPARE,
                    SideEffectComparison::COMPARE
                ),
                "{}",
                file.get_name()
            );
            let mut seen = IndexSet::<_>::default();
            let mut nodes = vec![root];
            let source: Arc<dyn StaticSourceFile> = file;
            while let Some(n) = nodes.pop() {
                if !seen.insert(n) {
                    continue;
                }
                assert_eq!(
                    (
                        n.get_lineno(&parsed),
                        n.get_charno(&parsed),
                        n.get_length(&parsed)
                    ),
                    (
                        n.get_lineno(&loaded),
                        n.get_charno(&loaded),
                        n.get_length(&loaded)
                    )
                );
                if n.get_static_source_file(&parsed)
                    .is_some_and(|s| Arc::ptr_eq(&s, &source))
                {
                    assert!(Arc::ptr_eq(
                        &n.get_static_source_file(&loaded).unwrap(),
                        &source
                    ));
                }
                nodes.extend(n.children(&parsed));
                if let Some(doc) = n.get_jsdoc_info(&parsed) {
                    nodes.extend(doc.get_type_nodes());
                }
            }
        }
        assert!(
            tested_type_transformations,
            "the es6 externs exercise nested feature sets"
        );
    }

    #[test]
    fn only_matching_resource_text_kind_and_config_use_the_snapshot() {
        let file = SourceFile::bundled_externs(Environment::BROWSER).remove(0);
        let code = file.read_source().unwrap();
        let config = &*closure_parsing::extern_snapshot::CONFIG;
        assert!(file.extern_snapshot(config, &code).is_none());
        file.set_kind(SourceKind::EXTERN);
        assert!(file.extern_snapshot(config, &code).is_some());
        for other in [
            config
                .to_builder()
                .set_strict_mode(StrictMode::SLOPPY)
                .build(),
            config
                .to_builder()
                .set_js_doc_parsing_mode(JsDocParsing::INCLUDE_ALL_COMMENTS)
                .build(),
            config
                .to_builder()
                .set_parse_inline_source_maps(false)
                .build(),
        ] {
            assert!(file.extern_snapshot(&other, &code).is_none());
        }
        let lookalike =
            SourceFile::from_code_with_kind(file.get_name(), code.as_text(), SourceKind::EXTERN);
        assert!(lookalike.extern_snapshot(config, &code).is_none());
        assert!(lookalike.bundled_dependency_info(&code).is_none());
        assert!(lookalike.bundled_declarations().is_none());
        file.set_code_deprecated("var replacement;");
        assert!(
            file.bundled_dependency_info(&file.read_source().unwrap())
                .is_none()
        );
        assert!(
            file.extern_snapshot(config, &file.read_source().unwrap())
                .is_none()
        );
        file.clear_cached_source();
        assert!(
            file.extern_snapshot(config, &file.read_source().unwrap())
                .is_some()
        );
        file.mark_as_closure_unaware_code();
        assert!(file.extern_snapshot(config, &code).is_none());
    }

    #[test]
    fn gathered_properties_follow_appended_statements_and_edits_to_detached_type_nodes() {
        use super::bundled_script::BundledScript;
        use crate::{
            compiler::Compiler,
            compiler_input::CompilerInput,
            compiler_options::{CompilerOptions, LanguageMode},
            compiler_pass::CompilerPass,
            gather_extern_properties::{GatherExternProperties, Mode},
        };
        use closure_rhino::{
            ir::IR,
            js_type_expression::JSTypeExpression,
            jsdoc_info::JSDocInfo,
            node::{NodeId, SnapshotUse},
        };

        fn load(file: SourceFile) -> (Compiler, NodeId) {
            let mut compiler = Compiler::new();
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            compiler.init_options(options);
            let input = CompilerInput::new_with_extern(file, true);
            let script = input.get_ast_root(&mut compiler);
            (compiler, script)
        }
        fn collect(pair: &mut (Compiler, NodeId), mode: Mode) -> Vec<String> {
            let (compiler, script) = pair;
            compiler.set_extern_properties(IndexSet::default());
            GatherExternProperties::new(compiler, mode).process(compiler, *script, *script);
            compiler
                .get_extern_properties()
                .unwrap()
                .iter()
                .cloned()
                .collect()
        }
        fn append(pair: &mut (Compiler, NodeId)) {
            let (compiler, script) = pair;
            let name = IR::name(compiler, "window");
            let prop = IR::getprop(compiler, name, "appendedProperty");
            let field = IR::string_key(compiler, "appendedField");
            let ty = compiler.new_node_with_child(Token::LB, field);
            let mut doc = JSDocInfo::builder();
            doc.record_type(Some(Arc::new(JSTypeExpression::new(ty, "extern.js"))));
            prop.set_jsdoc_info(compiler, doc.build());
            let stmt = IR::expr_result(compiler, prop);
            script.add_child_to_back(compiler, stmt);
        }
        fn change_old_jsdoc_field(pair: &mut (Compiler, NodeId)) {
            let (compiler, script) = pair;
            let mut nodes = vec![*script];
            while let Some(n) = nodes.pop() {
                if n.is_string_key(compiler) && n.get_string_ref(compiler) == "identifier" {
                    n.set_string(compiler, "changedTypeField");
                    return;
                }
                nodes.extend(n.children(compiler));
                if let Some(doc) = n.get_jsdoc_info_ref(compiler) {
                    nodes.extend(doc.get_type_nodes());
                }
            }
            panic!("fixture contains the identifier record field");
        }
        let bundled = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .find(|f| f.get_name() == "externs.zip//w3c_touch_event.js")
            .unwrap();
        let ordinary = SourceFile::from_code(bundled.get_name(), bundled.get_code().unwrap());
        let mut oracle = load(ordinary);
        let mut target = load(bundled);
        assert!(
            target
                .0
                .parsed_script_record::<BundledScript>(target.1, SnapshotUse::SyntaxAndJsDoc)
                .is_some()
        );
        for mode in [Mode::CHECK, Mode::OPTIMIZE, Mode::CHECK_AND_OPTIMIZE] {
            assert_eq!(collect(&mut target, mode), collect(&mut oracle, mode));
        }
        append(&mut target);
        append(&mut oracle);
        assert!(
            target
                .0
                .parsed_script_record::<BundledScript>(target.1, SnapshotUse::Syntax)
                .unwrap()
                .1
                .is_some()
        );
        for (mode, last) in [
            (Mode::CHECK, "appendedField"),
            (Mode::OPTIMIZE, "appendedProperty"),
        ] {
            let got = collect(&mut target, mode);
            assert_eq!(got, collect(&mut oracle, mode));
            assert_eq!(got.last().unwrap(), last);
        }
        change_old_jsdoc_field(&mut target);
        change_old_jsdoc_field(&mut oracle);
        assert!(
            target
                .0
                .parsed_script_record::<BundledScript>(target.1, SnapshotUse::SyntaxAndJsDoc)
                .is_none()
        );
        let fields = collect(&mut target, Mode::CHECK);
        assert_eq!(fields, collect(&mut oracle, Mode::CHECK));
        assert!(fields.iter().any(|s| s == "changedTypeField"));
    }

    #[test]
    fn declarations_preserve_the_source_cache_and_respect_overrides() {
        let file = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .find(|file| file.get_name() == "externs.zip//es6.js")
            .unwrap();
        file.set_kind(SourceKind::EXTERN);
        file.clear_cached_source();
        let records = file.bundled_declarations().unwrap();
        assert!(records.contains(&declarations::PROPERTY));
        assert!(file.state.lock().unwrap().code.is_none());
        file.set_code_deprecated("var replacement;");
        assert!(file.bundled_declarations().is_none());
        file.clear_cached_source();
        assert_eq!(file.bundled_declarations(), Some(records));
    }

    #[test]
    fn synthetic_block_markers_preserve_live_property_validation() {
        use crate::{
            compiler::Compiler,
            compiler_input::CompilerInput,
            compiler_options::{CompilerOptions, LanguageMode},
            compiler_pass::CompilerPass,
            gather_extern_properties::{GatherExternProperties, Mode},
        };
        use closure_rhino::node::{ObjectProp, Prop};
        use std::panic::{AssertUnwindSafe, catch_unwind};

        fn failure(file: SourceFile) -> String {
            let mut compiler = Compiler::new();
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            options.set_synthetic_block_start_marker("start".to_owned());
            compiler.init_options(options);
            let input = CompilerInput::new_with_extern(file, true);
            let script = input.get_ast_root(&mut compiler);
            let mut nodes = vec![script];
            let block = loop {
                let n = nodes.pop().unwrap();
                if n.is_block(&compiler) {
                    break n;
                }
                nodes.extend(n.children(&compiler));
            };
            block.put_prop(
                &mut compiler,
                Prop::SYNTHETIC,
                Some(ObjectProp::Node(block)),
            );
            let panic = catch_unwind(AssertUnwindSafe(|| {
                GatherExternProperties::new(&compiler, Mode::OPTIMIZE).process(
                    &mut compiler,
                    script,
                    script,
                );
            }))
            .unwrap_err();
            panic
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| panic.downcast_ref::<&str>().unwrap().to_string())
        }

        let file = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .find(|f| f.get_name() == "externs.zip//w3c_batterystatus.js")
            .unwrap();
        let ordinary = SourceFile::from_code_with_kind(
            file.get_name(),
            file.get_code().unwrap(),
            SourceKind::EXTERN,
        );
        let expected = failure(ordinary);
        assert!(expected.contains("UnsupportedOperationException"));
        assert_eq!(failure(file), expected);
    }

    #[test]
    fn lazy_scope_creation_reports_the_original_property_root() {
        use crate::{
            compiler::Compiler,
            compiler_options::{CompilerOptions, LanguageMode},
            compiler_pass::CompilerPass,
            var_check::VarCheck,
        };
        use std::panic::{AssertUnwindSafe, catch_unwind};

        fn failure(battery: SourceFile) -> String {
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            let mut compiler = Compiler::new();
            let module = SourceFile::from_code_with_kind(
                "other.js",
                "goog.loadModule(function() {});",
                SourceKind::EXTERN,
            );
            compiler.init(
                &[Arc::new(battery), Arc::new(module)],
                &[Arc::new(SourceFile::from_code("app.js", ""))],
                options,
            );
            compiler.parse_inputs();
            let externs = compiler.get_externs_root().unwrap();
            let root = compiler.get_js_root().unwrap();
            let panic = catch_unwind(AssertUnwindSafe(|| {
                VarCheck::new(&compiler).process(&mut compiler, externs, root);
            }))
            .unwrap_err();
            panic
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| panic.downcast_ref::<&str>().unwrap().to_string())
        }

        let file = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .find(|f| f.get_name() == "externs.zip//w3c_batterystatus.js")
            .unwrap();
        let ordinary = SourceFile::from_code_with_kind(
            file.get_name(),
            file.get_code().unwrap(),
            SourceKind::EXTERN,
        );
        let expected = failure(ordinary);
        assert!(
            expected.contains("Node(NAME BatteryManager): externs.zip//w3c_batterystatus.js:37:0"),
            "{expected}"
        );
        assert!(
            expected.contains("Parent(GETPROP prototype): externs.zip//w3c_batterystatus.js:37:15"),
            "{expected}"
        );
        assert_eq!(failure(file), expected);
    }

    #[test]
    fn missing_global_property_roots_preserve_original_extern_diagnostics() {
        use crate::{
            check_level::CheckLevel,
            compiler::Compiler,
            compiler_options::{CompilerOptions, LanguageMode},
            compiler_pass::CompilerPass,
            diagnostic_groups::EXTERNS_VALIDATION,
            var_check::VarCheck,
        };

        fn warnings(battery: SourceFile, extra: &str) -> Vec<String> {
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            options.set_warning_level(EXTERNS_VALIDATION.clone(), CheckLevel::WARNING);
            let mut compiler = Compiler::new();
            let extras = SourceFile::from_code_with_kind("extra.js", extra, SourceKind::EXTERN);
            compiler.init(
                &[Arc::new(extras), Arc::new(battery)],
                &[Arc::new(SourceFile::from_code("app.js", ""))],
                options,
            );
            compiler.parse_inputs();
            let externs = compiler.get_externs_root().unwrap();
            let root = compiler.get_js_root().unwrap();
            VarCheck::new(&compiler).process(&mut compiler, externs, root);
            compiler
                .get_warnings()
                .into_iter()
                .map(|w| w.to_string())
                .collect()
        }

        for (extra, missing) in [("", true), ("var Navigator;", false)] {
            let bundled = SourceFile::bundled_externs(Environment::BROWSER)
                .into_iter()
                .find(|f| f.get_name() == "externs.zip//w3c_batterystatus.js")
                .unwrap();
            let roots = bundled
                .bundled_script_summary()
                .unwrap()
                .global_property_roots
                .unwrap();
            assert!(roots.contains(&"Navigator"));
            let ordinary = SourceFile::from_code_with_kind(
                bundled.get_name(),
                bundled.get_code().unwrap(),
                SourceKind::EXTERN,
            );
            let expected = warnings(ordinary, extra);
            assert_eq!(expected.iter().any(|w| w.contains("Navigator")), missing);
            assert_eq!(warnings(bundled, extra), expected);
        }
    }

    /// The diagnostics of VariableReferenceCheck, every one enabled, after the passes before it
    /// that change the externs.
    fn variable_reference_diagnostics(
        extra_externs: &str,
        code: &str,
        skip: bool,
    ) -> (Vec<String>, usize) {
        use crate::{
            check_level::CheckLevel,
            compiler::Compiler,
            compiler_options::{CompilerOptions, LanguageMode},
            compiler_pass::CompilerPass,
            declared_global_externs_on_window::DeclaredGlobalExternsOnWindow,
            diagnostic_group::DiagnosticGroup,
            var_check::VAR_MULTIPLY_DECLARED_ERROR,
            variable_reference_check::*,
        };
        let mut options = CompilerOptions::new();
        options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
        for diagnostic in [
            &EARLY_REFERENCE,
            &EARLY_EXPORTS_REFERENCE,
            &REDECLARED_VARIABLE,
            &EARLY_REFERENCE_ERROR,
            &REASSIGNED_CONSTANT,
            &REDECLARED_VARIABLE_ERROR,
            &DECLARATION_NOT_DIRECTLY_IN_BLOCK,
            &UNUSED_LOCAL_ASSIGNMENT,
            &VAR_MULTIPLY_DECLARED_ERROR,
        ] {
            options.set_warning_level(DiagnosticGroup::for_type(diagnostic), CheckLevel::WARNING);
        }
        let mut externs: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .map(Arc::new)
            .collect();
        if !extra_externs.is_empty() {
            externs.push(Arc::new(SourceFile::from_code_with_kind(
                "extra.js",
                extra_externs,
                SourceKind::EXTERN,
            )));
        }
        let mut compiler = Compiler::new();
        compiler.init(
            &externs,
            &[Arc::new(SourceFile::from_code("app.js", code))],
            options,
        );
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();
        DeclaredGlobalExternsOnWindow::new(&compiler).process(&mut compiler, externs, root);
        let mut check = VariableReferenceCheck::new(&compiler);
        check.set_skip_bundled_externs(skip);
        check.process(&mut compiler, externs, root);
        let diagnostics = compiler
            .get_errors()
            .into_iter()
            .chain(compiler.get_warnings())
            .map(|e| e.to_string())
            .collect();
        (diagnostics, check.skipped_bundled_scripts())
    }

    /// `VariableReferenceCheck` leaves out the references in the bundled externs because they
    /// report nothing for the bundled externs alone, with every diagnostic of the pass enabled.
    /// An externs update that breaks this fails here.
    #[test]
    fn variable_reference_check_reports_nothing_for_the_bundled_externs() {
        // A report filtered by an @suppress tag still sets `hasErrors`, which is read only for a
        // const var: the bundled externs declare none.
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            file.set_kind(SourceKind::EXTERN);
            let file = Arc::new(file);
            let code = file.read_source().unwrap();
            let mut ast = Ast::new();
            let root = ParserRunner::parse(
                &mut ast,
                file.clone(),
                code.into_text(),
                &extern_snapshot::CONFIG,
                &mut AlwaysThrowsErrorReporter,
            )
            .ast
            .unwrap();
            assert!(
                root.children(&ast).all(|statement| !matches!(
                    statement.get_token(&ast),
                    Token::LET | Token::CONST | Token::CLASS
                )),
                "{}",
                file.get_name()
            );
        }
        let (diagnostics, skipped) = variable_reference_diagnostics("", "", false);
        assert_eq!(skipped, 0);
        assert_eq!(diagnostics, Vec::<String>::new());
        let (diagnostics, skipped) = variable_reference_diagnostics("", "", true);
        assert_eq!(
            skipped,
            SourceFile::bundled_externs(Environment::BROWSER).len()
        );
        assert_eq!(diagnostics, Vec::<String>::new());
    }

    #[test]
    fn variable_reference_check_skips_bundled_prefixes_without_changing_diagnostics() {
        let mut reported = 0;
        for (extra, code, skips) in [
            (
                "",
                "window['x'] = 1; Infinity = 2; Symbol.iterator; Array.prototype.y = 1;",
                true,
            ),
            (
                "",
                "let a = b; let b = 1; const c = 1; c = 2; d = 1; var d;",
                true,
            ),
            ("", "Array = 1; Array; function f() { return Array; }", true),
            (
                "var extra; Array.extra; extra = Symbol;",
                "extra = 1; Symbol = extra;",
                true,
            ),
            ("", "export var window = 1; window = 2;", true),
            ("", "var performance = 1; performance = 2;", false),
            ("", "Symbol(); function Symbol() {}", false),
            ("", "{ let Array = 1; } try {} catch (Map) {}", false),
            ("var Array;", "Array = 2;", false),
            ("function Map() {}", "", false),
        ] {
            let (expected, skipped) = variable_reference_diagnostics(extra, code, false);
            assert_eq!(skipped, 0);
            let (actual, skipped) = variable_reference_diagnostics(extra, code, true);
            assert_eq!(skipped > 0, skips, "{extra} / {code}");
            assert_eq!(actual, expected, "{extra} / {code}");
            reported += expected.len();
        }
        assert!(reported >= 5, "{reported}");
    }

    /// AnalyzePrototypeProperties marks the names of the GETPROPs and class members of the
    /// externs; for a `normalize_clean` script that is its `properties` summary. StrictModeCheck
    /// finds nothing to report in such a script.
    #[test]
    fn clean_scripts_summarize_the_marked_extern_properties() {
        use closure_rhino::node::NodeId;
        fn marked(ast: &Ast, n: NodeId, names: &mut IndexSet<String>) {
            for c in n.children(ast) {
                marked(ast, c, names);
            }
            if matches!(
                n.get_token(ast),
                Token::GETPROP | Token::MEMBER_FUNCTION_DEF | Token::GETTER_DEF | Token::SETTER_DEF
            ) {
                names.insert(n.get_string_ref(ast).to_string_lossy());
            }
        }
        let mut checked = 0;
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            file.set_kind(SourceKind::EXTERN);
            let Some(summary) = file.bundled_script_summary() else {
                continue;
            };
            if !summary.normalize_clean {
                continue;
            }
            let file = Arc::new(file);
            let code = file.read_source().unwrap();
            let mut ast = Ast::new();
            let root = ParserRunner::parse(
                &mut ast,
                file.clone(),
                code.into_text(),
                &extern_snapshot::CONFIG,
                &mut AlwaysThrowsErrorReporter,
            )
            .ast
            .unwrap();
            let mut names = IndexSet::default();
            marked(&ast, root, &mut names);
            assert!(
                names.iter().eq(summary.properties.iter()),
                "{}",
                file.get_name()
            );
            // StrictModeCheck reports nothing for such a script.
            let mut nodes = vec![root];
            while let Some(n) = nodes.pop() {
                let strict_target = n.is_assign(&ast)
                    && n.get_first_child(&ast).is_some_and(|lhs| {
                        lhs.is_name(&ast)
                            && (lhs.get_string_ref(&ast) == "arguments"
                                || lhs.get_string_ref(&ast) == "eval")
                    });
                let checked_shape = matches!(
                    n.get_token(&ast),
                    Token::DELPROP | Token::WITH | Token::CLASS
                ) || (n.is_object_lit(&ast) && n.has_children(&ast));
                assert!(!strict_target && !checked_shape, "{}", file.get_name());
                nodes.extend(n.children(&ast));
            }
            checked += 1;
        }
        assert!(checked > 100, "{checked}");
    }

    #[test]
    fn declarations_require_the_snapshot_loaded_for_this_script() {
        use crate::{
            compiler::Compiler,
            compiler_input::CompilerInput,
            compiler_options::{CompilerOptions, LanguageMode},
        };

        let file = Arc::new(
            SourceFile::bundled_externs(Environment::BROWSER)
                .into_iter()
                .find(|file| file.get_name() == "externs.zip//es6.js")
                .unwrap(),
        );
        let input = CompilerInput::new_with_extern(file.clone(), true);
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
        compiler.init_options(options);
        let original = input.get_ast_root(&mut compiler);
        assert!(input.bundled_declarations(original).is_some());

        input.clear_ast();
        file.set_code_deprecated("var replacement;");
        let replacement = input.get_ast_root(&mut compiler);
        assert!(!file.has_source_in_memory());
        assert!(file.bundled_declarations().is_some());
        assert!(input.bundled_declarations(replacement).is_none());
        assert!(input.bundled_declarations(original).is_none());

        input.clear_ast();
        let reloaded = input.get_ast_root(&mut compiler);
        assert!(input.bundled_declarations(reloaded).is_some());
        assert!(input.bundled_declarations(replacement).is_none());
        let shadow = closure_rhino::ir::IR::script(&mut compiler);
        shadow.set_static_source_file(&mut compiler, Some(file));
        shadow.set_is_in_closure_unaware_subtree(&mut compiler, true);
        input.init_shadow_ast(&compiler, shadow);
        assert!(input.bundled_declarations(shadow).is_none());
        assert!(input.bundled_declarations(reloaded).is_none());
    }

    #[test]
    fn cached_sizes_and_overrides_preserve_utf16_source_reads() {
        use closure_resources::abstract_command_line_runner::AbstractCommandLineRunner;
        let resources = AbstractCommandLineRunner::get_builtin_externs(Environment::BROWSER);
        for (file, resource) in SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .zip(resources)
        {
            let expected = SourceFile::from_code(&resource.path, resource.get_code());
            assert!(!file.has_source_in_memory());
            assert_eq!(file.get_num_lines(), expected.get_num_lines());
            assert_eq!(file.get_num_bytes(), expected.get_num_bytes());
            assert!(file.has_source_in_memory());
            if let CodeLoader::Preloaded {
                preloaded_code: SourceCode::Bundled(source),
            } = &file.loader
            {
                assert!(source.text.get().is_none());
            }
            let original = file.get_code().unwrap();
            assert_eq!(original, expected.get_code().unwrap());
            assert_eq!(file.get_proto(), expected.get_proto());
            file.set_code_deprecated("\u{feff}x\u{1f642}\r\n\u{2028}\u{2029}");
            assert_eq!((file.get_num_bytes(), file.get_num_lines()), (7, 4));
            file.clear_cached_source();
            assert!(!file.has_source_in_memory());
            assert!(file.load_code_uncached().unwrap().ptr_eq(&original));
            assert!(!file.has_source_in_memory());
            assert!(file.get_code().unwrap().ptr_eq(&original));
            assert_eq!(file.get_num_lines(), expected.get_num_lines());
            assert_eq!(file.get_num_bytes(), expected.get_num_bytes());
        }
    }
    #[test]
    fn files_requiring_parse_diagnostics_use_source() {
        let file = Arc::new(SourceFile::from_code_with_kind(
            "extern.js",
            "var = ;",
            SourceKind::EXTERN,
        ));
        let code = file.get_code().unwrap();
        assert!(extern_snapshot::generate(file, code).is_none());
    }

    #[test]
    fn fast_bundle_matches_legacy_snapshots_across_all_bundled_externs() {
        use closure_rhino::js_type_expression::JSTypeExpression;
        // Read ahead or not, how many nodes there are before (a compiler has 3), whether one of
        // them is the implicit template bound, and how many scripts are left unused.
        for (ahead, before, with_bound, skipped, unused) in [
            (false, 1, false, 0, 0),
            (false, 3, false, 0, 0),
            (true, 3, false, 0, 0),
            (true, 2, false, 0, 128),
            (true, 2, true, 0, 128),
            (true, 3, false, 1, 128),
        ] {
            let record_loaded_props = before != 1;
            let bundle = parse_fast_extern_bundle();
            if ahead {
                bundle.read_ahead();
                assert_eq!(bundle.externs_read_ahead(), 128);
            }
            let mut fast = Ast::new();
            let mut legacy = Ast::new();
            for ast in [&mut fast, &mut legacy] {
                for _ in 0..before {
                    ast.new_node(Token::EMPTY);
                }
                if with_bound {
                    JSTypeExpression::implicit_template_bound(ast);
                }
            }
            let mut count = 0usize;
            for file in SourceFile::bundled_externs(Environment::BROWSER)
                .into_iter()
                .skip(skipped)
            {
                file.set_kind(SourceKind::EXTERN);
                let file = Arc::new(file);
                let code = file.read_source().unwrap();
                let Some(fast_idx) = file.fast_extern_index(&extern_snapshot::CONFIG, &code) else {
                    assert!(
                        file.extern_snapshot(&extern_snapshot::CONFIG, &code)
                            .is_none()
                    );
                    continue;
                };
                let legacy_bytes = file
                    .extern_snapshot(&extern_snapshot::CONFIG, &code)
                    .unwrap();
                let start = fast.node_count();
                let fast_res = bundle.load(fast_idx, &mut fast, file.clone(), record_loaded_props);
                let legacy_res = extern_snapshot::load(legacy_bytes, &mut legacy, file.clone());
                assert_eq!(fast_res.features, legacy_res.features);
                let fast_root = fast_res.ast.unwrap();
                let legacy_root = legacy_res.ast.unwrap();
                if let Some(data) = file.bundled_script_summary() {
                    fast.watch_parsed_nodes(start, fast_root, data);
                    legacy.watch_parsed_nodes(start, legacy_root, data);
                }
                closure_rhino::node::snapshot::verify_loaded_range(
                    &fast,
                    &legacy,
                    start,
                    fast_root,
                    legacy_root,
                    record_loaded_props,
                    file.get_name(),
                );
                count += 1;
            }
            assert!(count >= 120, "{count}");
            assert_eq!(bundle.externs_read_ahead(), unused);
            if record_loaded_props {
                assert_eq!(fast.loaded_prop_records(), legacy.loaded_prop_records());
            } else {
                assert_eq!(fast.loaded_prop_records(), 0);
            }
        }
    }

    /// The ids that `read_ahead` counts on are the ones a compiler gives.
    #[test]
    fn a_compiler_takes_the_externs_read_ahead() {
        use crate::{compiler::Compiler, compiler_options::CompilerOptions};
        super::read_ahead();
        let externs: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .map(Arc::new)
            .collect();
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(crate::compiler_options::LanguageMode::ECMASCRIPT_NEXT);
        compiler.init(&externs, &[], options);
        compiler.parse_inputs();
        assert_eq!(fast_extern_bundle().externs_read_ahead(), 0);
    }

    /// The table made at build time holds what a walk of the loaded script finds, and the script
    /// has only the shapes the passes that use the table count on.
    #[test]
    fn node_tables_match_a_walk_of_each_script() {
        use crate::{
            ast_validator::AstValidator, compiler::Compiler, compiler_options::CompilerOptions,
        };
        use closure_rhino::fast_hash::IndexMap;

        fn has_name(ast: &Ast, n: NodeId) -> bool {
            n.is_name(ast) || n.children(ast).any(|child| has_name(ast, child))
        }

        fn walk(
            ast: &Ast,
            n: NodeId,
            names: &mut IndexMap<JsString, IndexSet<NodeId>>,
            params: &mut Vec<NodeId>,
        ) {
            match n.get_token(ast) {
                Token::PARAM_LIST => {
                    let mut seen = IndexSet::<&JsString>::default();
                    for param in n.children(ast) {
                        assert!(param.is_name(ast) && !param.has_children(ast));
                        assert!(param.get_jsdoc_info(ast).is_none());
                        assert!(seen.insert(param.get_string_ref(ast)));
                        params.push(param);
                    }
                    return;
                }
                Token::NAME if !n.get_string_ref(ast).is_empty() => {
                    names.entry(n.get_string(ast)).or_default().insert(n);
                }
                Token::NAME => assert!(n.is_first_child_of(ast, n.get_parent(ast))),
                Token::BLOCK => {
                    assert!(n.get_parent(ast).unwrap().is_function(ast));
                    for statement in n.children(ast) {
                        assert!(statement.is_return(ast));
                        assert!(!has_name(ast, statement));
                    }
                    return;
                }
                Token::ASSIGN => assert!(!n.get_first_child(ast).unwrap().is_name(ast)),
                Token::VAR => assert!(n.has_one_child(ast)),
                Token::SCRIPT
                | Token::EMPTY
                | Token::EXPR_RESULT
                | Token::FUNCTION
                | Token::GETPROP
                | Token::GETELEM
                | Token::OBJECTLIT
                | Token::STRING_KEY
                | Token::ARRAYLIT
                | Token::NULL
                | Token::TRUE
                | Token::FALSE
                | Token::NUMBER
                | Token::NEG
                | Token::STRINGLIT => {}
                other => panic!("unexpected {other:?}"),
            }
            for child in n.children(ast) {
                walk(ast, child, names, params);
            }
        }

        let files: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .map(Arc::new)
            .collect();
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(crate::compiler_options::LanguageMode::ECMASCRIPT_NEXT);
        compiler.init(&files, &[], options);
        compiler.parse_inputs();
        let mut used = IndexMap::<u16, (JsString, usize)>::default();
        let mut without_table = Vec::new();
        for file in &files {
            let name = file.get_name();
            let script = compiler.get_script_node(name).unwrap();
            let (facts, suffix) = compiler
                .parsed_script_record::<bundled_script::BundledScript>(
                    script,
                    SnapshotUse::SyntaxNamesAndJsDoc,
                )
                .unwrap();
            assert_eq!(suffix, None);
            let Some(table) = ScriptNames::of(&compiler, script, facts) else {
                without_table.push(name.rsplit('/').next().unwrap().to_owned());
                continue;
            };
            let ast: &Ast = &compiler;

            let globals: Vec<NodeId> = script
                .children(ast)
                .filter(|statement| {
                    matches!(statement.get_token(ast), Token::VAR | Token::FUNCTION)
                })
                .map(|statement| statement.get_first_child(ast).unwrap())
                .collect();
            assert_eq!(table.globals().collect::<Vec<_>>(), globals, "{name}");

            let mut names = IndexMap::default();
            let mut params = Vec::new();
            walk(ast, script, &mut names, &mut params);
            let listed: Vec<_> = table.params().collect();
            assert_eq!(
                listed.iter().map(|&(param, _)| param).collect::<Vec<_>>(),
                params,
                "{name}"
            );
            for (param, index) in listed {
                let entry = used
                    .entry(index)
                    .or_insert_with(|| (param.get_string(ast), 0));
                assert_eq!(entry.0, *param.get_string_ref(ast));
                entry.1 += 1;
            }
            assert_eq!(table.references().len(), names.len(), "{name}");
            for (reference, nodes) in table.references() {
                assert_eq!(nodes.collect::<IndexSet<_>>(), names[reference], "{name}");
            }
            assert_eq!(
                facts
                    .referenced_names()
                    .unwrap()
                    .collect::<IndexSet<JsString>>(),
                facts
                    .extern_referenced_names
                    .unwrap()
                    .iter()
                    .map(|&name| JsString::from(name))
                    .collect::<IndexSet<_>>()
            );
            assert_eq!(
                facts.referenced_names().unwrap().len(),
                names.len(),
                "{name}"
            );
        }
        // The first declares `arguments`, the others have statements the tables do not describe.
        assert_eq!(
            without_table,
            ["es3.js", "asynccontext.js", "whatwg_encoding.js"]
        );
        for (index, (name, count)) in used {
            for id in 1..=count as i32 {
                assert_eq!(
                    RENAMED_PARAMS.get(index, id),
                    Some(JsString::from(format!("{name}$jscomp${id}")))
                );
            }
            assert_eq!(RENAMED_PARAMS.get(index, count as i32 + 1), None);
            assert_eq!(RENAMED_PARAMS.get(index, 0), None);
        }

        // AstValidator leaves these scripts out because they are valid.
        let mut with_validated_props = Vec::new();
        for file in &files {
            let script = compiler.get_script_node(file.get_name()).unwrap();
            if !compiler.parsed_nodes_have_no_validated_props(script) {
                with_validated_props.push(file.get_name());
            }
            let first = script.get_first_child(&compiler);
            AstValidator::new(&compiler).validate_statements(&mut compiler, first);
        }
        assert!(with_validated_props.len() < 5, "{with_validated_props:?}");
    }

    /// Everything a compilation shows, and the externs it leaves.
    fn compile_with(
        environment: &[&str],
        extra_externs: &str,
        code: &str,
        bundled: bool,
        configure: &dyn Fn(&mut crate::compiler_options::CompilerOptions),
    ) -> (String, Vec<String>, String) {
        use crate::{
            compilation_level::CompilationLevel, compiler::Compiler,
            compiler_options::CompilerOptions,
        };
        let mut externs: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .filter(|file| {
                environment.is_empty()
                    || environment
                        .iter()
                        .any(|name| file.get_name().ends_with(name))
            })
            .map(|file| {
                Arc::new(if bundled {
                    file
                } else {
                    SourceFile::from_code_with_kind(
                        file.get_name(),
                        file.get_code().unwrap(),
                        SourceKind::EXTERN,
                    )
                })
            })
            .collect();
        externs.push(Arc::new(SourceFile::from_code_with_kind(
            "extra.js",
            extra_externs,
            SourceKind::EXTERN,
        )));
        let mut options = CompilerOptions::new();
        CompilationLevel::SIMPLE_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
        configure(&mut options);
        let mut compiler = Compiler::new();
        compiler.compile(
            &externs,
            &[Arc::new(SourceFile::from_code("app.js", code))],
            options,
        );
        let diagnostics = compiler
            .get_errors()
            .into_iter()
            .chain(compiler.get_warnings())
            .map(|error| error.to_string())
            .collect();
        let externs = compiler.get_externs_root().unwrap();
        (
            compiler.to_source().to_string(),
            diagnostics,
            externs.to_string_tree(&compiler),
        )
    }

    fn assert_bundled_like_ordinary_externs(
        environment: &[&str],
        extra_externs: &str,
        code: &str,
        configure: &dyn Fn(&mut crate::compiler_options::CompilerOptions),
    ) -> (String, Vec<String>, String) {
        let [actual, expected] = [true, false]
            .map(|bundled| compile_with(environment, extra_externs, code, bundled, configure));
        assert_eq!(actual.0, expected.0, "{extra_externs} {code}");
        assert_eq!(actual.1, expected.1, "{extra_externs} {code}");
        // Normalize reports the renamed parameters of a bundled script as a change of the script,
        // not of the functions, and does not mark the empty name of a function.
        let comparable = |tree: &str| -> Vec<String> {
            tree.lines()
                .map(|line| {
                    if line.trim_start().starts_with("NAME  ") {
                        line.replace(" [is_constant_name: 1]", "")
                    } else {
                        line.to_owned()
                    }
                })
                .map(|line| match line.split_once(" [change_time: ") {
                    Some((before, after)) => {
                        format!("{before}{}", after.split_once(']').unwrap().1)
                    }
                    None => line,
                })
                .collect()
        };
        let trees = [&actual, &expected].map(|result| comparable(&result.2));
        for (actual, expected) in trees[0].iter().zip(&trees[1]) {
            assert_eq!(actual, expected, "{extra_externs} {code}");
        }
        assert_eq!(trees[0].len(), trees[1].len());
        actual
    }

    /// The passes that leave the bundled externs out change and report what they do for the same
    /// files as ordinary externs.
    #[test]
    fn compilations_with_bundled_externs_match_those_with_ordinary_ones() {
        let (_, _, tree) =
            assert_bundled_like_ordinary_externs(&[], "", "alert(document.title);", &|_| {});
        assert!(tree.contains("$jscomp$1"));
        assert!(tree.contains("[is_constant_name: 1]"));
    }

    #[test]
    fn a_few_bundled_externs_match_ordinary_ones_when_code_interferes() {
        const FILES: &[&str] = &["/es3.js", "/es6.js", "/window.js", "/asynccontext.js"];
        const NO_WINDOW: &[&str] = &["/es3.js", "/es6.js"];
        let same = |environment, extra, code| {
            assert_bundled_like_ordinary_externs(environment, extra, code, &|_| {})
        };
        // A `window` declared elsewhere, or not at all.
        same(NO_WINDOW, "", "Array; window;");
        same(NO_WINDOW, "var window;", "Array; window.Array;");
        same(NO_WINDOW, "", "var window; Array;");
        same(FILES, "/** @const */ var window;", "window.x = 1;");
        // Names like those that Normalize makes, in the externs, in globals and in functions.
        let (_, _, tree) = same(FILES, "var value$jscomp$1; var value$jscomp$3;", "");
        assert!(tree.contains("value$jscomp$2"));
        for code in [
            "function f(value$jscomp$1) { return value$jscomp$1; } f(1);",
            "var value$jscomp$2 = 1; function f(value) { return value; } f(value$jscomp$2);",
            "(function() { var opt_x$jscomp$1 = 1, x$jscomp$2$jscomp$3 = 2; x$jscomp$2$jscomp$3 })();",
            "function value(value) { return value } value(1);",
        ] {
            same(FILES, "", code);
        }
        // Declarations of the same names.
        for (extra, code) in [
            ("", "var Array = 1; Array = 2;"),
            ("", "function Symbol() {} Symbol();"),
            ("", "let Infinity = 1;"),
            ("var Array; /** @const */ var Map = {};", "Map = 1;"),
            ("Array.extra; undeclared.x; undeclared;", "undeclared();"),
            ("/** @const */ var Set2 = Set; Set2.NAME = 1;", "Set2.NAME;"),
            ("function f(a, a) {} class C { m(a) {} }", "f(new C)"),
            ("", "delete Array; eval = 1; arguments = 2; window = 3;"),
            ("", "const window = 1; window = 2; const Array = 3;"),
            ("", "import {x as Array} from './other.js'; Array;"),
        ] {
            same(FILES, extra, code);
        }
    }

    #[test]
    fn bundled_externs_match_ordinary_ones_under_other_options() {
        use crate::{check_level::CheckLevel, diagnostic_groups};
        const FILES: &[&str] = &["/es3.js", "/es6.js", "/window.js"];
        let code = "var a = Array, b = window; foo: while (a) { b(); break foo; }";
        let configurations: &[&dyn Fn(&mut crate::compiler_options::CompilerOptions)] = &[
            &|options| {
                options.set_synthetic_block_start_marker("start".to_owned());
                options.set_synthetic_block_end_marker("end".to_owned());
            },
            &|options| options.set_checks_only(true),
            &|options| {
                for group in [
                    &diagnostic_groups::EXTERNS_VALIDATION,
                    &diagnostic_groups::ES5_STRICT,
                    &diagnostic_groups::CONST,
                    &diagnostic_groups::CHECK_VARIABLES,
                ] {
                    options.set_warning_level((*group).clone(), CheckLevel::WARNING);
                }
            },
            &|options| {
                crate::compilation_level::CompilationLevel::ADVANCED_OPTIMIZATIONS
                    .set_options_for_compilation_level(options);
            },
        ];
        for configure in configurations {
            for extra in ["", "Array.x = Array2; window.Array = 1;"] {
                assert_bundled_like_ordinary_externs(FILES, extra, code, *configure);
            }
        }
    }

    /// PureFunctionIdentifier leaves out the definitions that make no difference.
    #[test]
    fn calls_of_bundled_externs_have_the_side_effects_of_ordinary_ones() {
        const FILES: &[&str] = &[
            "/es3.js",
            "/es5.js",
            "/es6.js",
            "/window.js",
            "/w3c_dom1.js",
            "/w3c_event.js",
            "/html5.js",
        ];
        for (extra, code) in [
            (
                "",
                "Math.max(1, 2); Math.random(); 'a'.trim(); window.Math.min(1); alert(3);",
            ),
            (
                "",
                "new Map; new Array(3); new Promise(alert); Object.keys({}); [].push(1);",
            ),
            ("", "var f = window.parseInt, g = window.alert; f(1); g(2);"),
            (
                "",
                "({ trim: function() { window.x = 1; } }).trim(); 'a'.trim(); ''.trimEnd();",
            ),
            (
                "",
                "function Map2() {} Map2.prototype.trim = function() {}; new Map2().trim();",
            ),
            (
                "",
                "/** @nosideeffects */ window.f = function() { alert(1); }; window.f(); window.f;",
            ),
            (
                "",
                "/** @nosideeffects */ String.prototype.trim = function() { alert(1); }; ''.trim();",
            ),
            (
                "",
                "class A extends Map { get trim() { return alert; } } new A; ''.trim();",
            ),
            (
                "/** @nosideeffects */ function pure() {} var alias = pure;",
                "alias(); pure();",
            ),
            (
                "/** @const */ var ns = {}; ns.trim = Math.random; ns.a = ns.b = ns.trim;",
                "ns.a();",
            ),
            (
                "ns.stub; var ns; String.prototype.trim;",
                "''.trim(); ns.stub();",
            ),
        ] {
            assert_bundled_like_ordinary_externs(FILES, extra, code, &|options| {
                crate::compilation_level::CompilationLevel::ADVANCED_OPTIMIZATIONS
                    .set_options_for_compilation_level(options);
                options.set_warning_level(
                    crate::diagnostic_groups::ARTIFICIAL_FUNCTION_PURITY_VALIDATION.clone(),
                    crate::check_level::CheckLevel::WARNING,
                );
            });
        }
    }
}
