/*
 * Copyright 2009 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CompilerInput.java.

#![allow(clippy::collapsible_if)] // Preserve Java statement order and borrowing branches.
use crate::lazy_parsed_dependency_info::LazyParsedDependencyInfo;
use crate::{
    abstract_compiler::{AbstractCompiler, ConfigContext, READ_ERROR},
    deps::{
        dependency_info::{DependencyInfo, Require},
        module_loader::ModulePath,
        simple_dependency_info::SimpleDependencyInfo,
    },
    js_chunk::{JSChunk, JSChunkFields},
    js_error::JSError,
    source_file::{SourceFile, bundled_script::BundledScript},
};
use closure_parsing::{parser::feature_set::FeatureSet, parser_runner::ParserRunner};
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{
    input_id::InputId,
    ir::IR,
    java_lang::io_exception::IOException,
    js_string::JsString,
    node::{Ast, NodeId, ObjectProp, Prop, SnapshotUse},
    static_source_file::{SourceKind, StaticSourceFile},
    token::Token,
};
use std::{
    fmt,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, MutexGuard, Weak},
};

/// Shared Java object identity; the source and InputId are immutable.
/// Java's CompilerInput object; clones share it (Java reference semantics). One `Arc` around all
/// fields, so a clone costs one reference-count update instead of three (performance divergence).
#[derive(Clone)]
pub struct CompilerInput(Arc<CompilerInputFields>);
pub struct CompilerInputFields {
    id: Arc<InputId>,
    source_file: Arc<SourceFile>,
    pub(crate) state: Mutex<CompilerInputData>,
}
impl std::ops::Deref for CompilerInput {
    type Target = CompilerInputFields;
    fn deref(&self) -> &CompilerInputFields {
        &self.0
    }
}
#[derive(Default)]
pub(crate) struct CompilerInputData {
    chunk: Option<Weak<JSChunkFields>>,
    ast: JsAst,
    dependency_info: Option<SimpleDependencyInfo>,
    lazy_load_flags: Option<IndexMap<String, String>>,
    is_lazy_dependency_info: bool,
    extra_requires: Vec<Require>,
    extra_provides: Vec<String>,
    ordered_requires: Vec<Require>,
    dynamic_requires: Vec<String>,
    require_dynamic_imports: Vec<String>,
    has_full_parse_dependency_info: bool,
    js_module_type: ModuleType,
    typed_scope: Option<crate::typed_scope::TypedScope>,
    compiler: bool,
    module_path: Option<ModulePath>,
}
impl CompilerInputData {
    fn dependencies(&self) -> &SimpleDependencyInfo {
        self.dependency_info
            .as_ref()
            .expect("dependencies initialized")
    }
}

#[derive(Default)]
struct JsAst {
    root: Option<NodeId>,
    from_bundled_snapshot: bool,
    source_info_annotated: bool,
    from_typed_ast: bool,
    features: Option<FeatureSet>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModuleType {
    #[default]
    NONE,
    GOOG,
    ES6,
    COMMONJS,
    JSON,
    IMPORTED_SCRIPT,
}
impl CompilerInput {
    // port: CompilerInput#CompilerInput(SourceFile)
    pub fn new(file: impl Into<Arc<SourceFile>>) -> Self {
        Self::new_with_extern(file, false)
    }
    // port: CompilerInput#CompilerInput(SourceFile, boolean)
    pub fn new_with_extern(file: impl Into<Arc<SourceFile>>, is_extern: bool) -> Self {
        let file = file.into();
        let id = InputId::new(file.get_name());
        Self::new_with_id(file, id, is_extern)
    }
    // port: CompilerInput#CompilerInput(SourceFile, InputId, boolean)
    pub fn new_with_id(
        source_file: impl Into<Arc<SourceFile>>,
        id: InputId,
        is_extern: bool,
    ) -> Self {
        let input = Self(Arc::new(CompilerInputFields {
            source_file: source_file.into(),
            id: Arc::new(id),
            state: Mutex::new(CompilerInputData::default()),
        }));
        if is_extern {
            input.set_is_extern();
        }
        input
    }
    pub fn get_source_file_arc(&self) -> Arc<SourceFile> {
        self.source_file.clone()
    }
    // port: CompilerInput#getAstRoot
    pub fn get_ast_root(&self, compiler: &mut AbstractCompiler) -> NodeId {
        let root = self.get_js_ast_root(compiler);
        assert!(root.is_script(compiler));
        assert!(root.get_input_id(compiler).is_some());
        root
    }
    // port: CompilerInput.JsAst#getAstRoot
    fn get_js_ast_root(&self, compiler: &mut AbstractCompiler) -> NodeId {
        if self.is_parsed() {
            return self.state.lock().unwrap().ast.root.unwrap();
        }
        if let Some(ast_root_source) =
            compiler.get_typed_ast_deserializer(self.source_file.as_ref())
        {
            let root = ast_root_source(compiler);
            let features = crate::node_util::NodeUtil::get_feature_set_of_script(compiler, root);
            let mut state = self.state.lock().unwrap();
            state.ast.root = Some(root);
            state.ast.from_bundled_snapshot = false;
            state.ast.source_info_annotated = false;
            state.ast.from_typed_ast = true;
            state.ast.features = features;
        } else {
            self.parse(compiler);
        }
        let root = self.state.lock().unwrap().ast.root.unwrap();
        let source: Arc<dyn StaticSourceFile> = self.source_file.clone();
        assert!(Arc::ptr_eq(
            &root.get_static_source_file(compiler).unwrap(),
            &source
        ));
        root.set_input_id(compiler, Some(self.id.clone()));
        self.source_file.clear_cached_source();
        root
    }
    // port: CompilerInput.JsAst#isParsed
    pub(crate) fn is_parsed(&self) -> bool {
        self.state.lock().unwrap().ast.root.is_some()
    }
    pub(crate) fn was_source_info_annotated(&self) -> bool {
        self.state.lock().unwrap().ast.source_info_annotated
    }
    pub(crate) fn was_from_typed_ast(&self) -> bool {
        self.state.lock().unwrap().ast.from_typed_ast
    }
    // port: CompilerInput.JsAst#parse
    fn parse(&self, compiler: &mut AbstractCompiler) {
        let config = compiler.get_parser_config(if self.source_file.is_extern() {
            ConfigContext::EXTERNS
        } else {
            ConfigContext::DEFAULT
        });
        // Rust-only (performance divergence): when the source is not yet in memory and a preparse
        // worker already loaded and parsed it uncached, take both the AST and its decoded
        // `JsString` directly without reading/decoding the file a second time or scanning it.
        let unified_taken = if !compiler.ast.is_tracking_changes()
            && !self.source_file.has_source_in_memory()
            && crate::parallel_parse::unified_preparse_mode()
                != crate::parallel_parse::UnifiedPreparseMode::Off
        {
            crate::parallel_parse::take_unified(compiler, self, &config)
        } else {
            None
        };
        if let Some((result, errors, code, srcinfo_annotated)) = unified_taken {
            if crate::parallel_parse::unified_preparse_mode()
                == crate::parallel_parse::UnifiedPreparseMode::Verify
            {
                let disk_code = self
                    .source_file
                    .load_code_uncached()
                    .expect("CLOSURE_RS_UNIFIED_PREPARSE=verify: load_code_uncached failed");
                assert_eq!(
                    code,
                    disk_code,
                    "CLOSURE_RS_UNIFIED_PREPARSE=verify: preparsed code differs from disk for {}",
                    self.get_name()
                );
            }
            // Populate `num_bytes`/`num_lines_pending` identically to `read_source()`;
            // `clear_cached_source()` in `get_js_ast_root` finalizes `num_lines` and drops `code`.
            self.source_file.set_code_deprecated(code);
            self.finish_parse(compiler, result, errors, false, srcinfo_annotated);
        } else {
            match self.source_file.read_source() {
                Ok(code) => {
                    // Install the extern or worker result when this input is requested, preserving
                    // shared arena ids and diagnostic order. A caller tracking individual parser
                    // mutations needs the source parse.
                    let fast_idx = if !compiler.ast.is_tracking_changes()
                        && SourceFile::fast_extern_load_enabled()
                    {
                        self.source_file.fast_extern_index(&config, &code)
                    } else {
                        None
                    };
                    let legacy_snapshot =
                        if fast_idx.is_none() && !compiler.ast.is_tracking_changes() {
                            self.source_file.extern_snapshot(&config, &code)
                        } else {
                            None
                        };
                    let from_bundled_snapshot = fast_idx.is_some() || legacy_snapshot.is_some();
                    let (result, errors, srcinfo_annotated) = if let Some(fast_idx) = fast_idx {
                        let start = compiler.ast.node_count();
                        let record_loaded_props = compiler.get_options().is_typechecking_enabled()
                            || compiler.get_options().get_infer_types();
                        let verify_ctx = SourceFile::fast_extern_load_verify().then(|| {
                            (
                                compiler.ast.presence_summary(),
                                compiler
                                    .ast
                                    .implicit_template_bound_root()
                                    .map(|n| n.arena_index()),
                            )
                        });
                        let result = SourceFile::load_fast_extern(
                            fast_idx,
                            &mut compiler.ast,
                            self.source_file.clone(),
                            record_loaded_props,
                        );
                        let summary = self.source_file.bundled_script_summary();
                        if let (Some(root), Some(data)) = (result.ast, summary) {
                            compiler.ast.watch_parsed_nodes(start, root, data);
                        }
                        if let Some((presence_before, bound_slot_before)) = verify_ctx {
                            let legacy_bytes = self
                                .source_file
                                .extern_snapshot(&config, &code)
                                .expect("fast bundled extern must have matching legacy snapshot");
                            let mut shadow = closure_rhino::node::Ast::new();
                            shadow.reserve_nodes(compiler.ast.node_count() as usize);
                            for i in 0..start as usize {
                                if bound_slot_before == Some(i) {
                                    closure_rhino::js_type_expression::JSTypeExpression::implicit_template_bound(&mut shadow);
                                } else {
                                    shadow.new_node(Token::EMPTY);
                                }
                            }
                            shadow.set_presence_summary(presence_before);
                            let legacy = closure_parsing::extern_snapshot::load(
                                legacy_bytes,
                                &mut shadow,
                                self.source_file.clone(),
                            );
                            if let (Some(legacy_root), Some(data)) = (legacy.ast, summary) {
                                shadow.watch_parsed_nodes(start, legacy_root, data);
                            }
                            assert_eq!(
                                result.features,
                                legacy.features,
                                "{}: fast extern features mismatch",
                                self.source_file.get_name()
                            );
                            closure_rhino::node::snapshot::verify_loaded_range(
                                &compiler.ast,
                                &shadow,
                                start,
                                result.ast.expect("fast extern root"),
                                legacy.ast.expect("legacy extern root"),
                                record_loaded_props,
                                self.source_file.get_name(),
                            );
                        }
                        (result, Vec::new(), false)
                    } else if let Some(bytes) = legacy_snapshot {
                        let start = compiler.ast.node_count();
                        let result = closure_parsing::extern_snapshot::load(
                            bytes,
                            &mut compiler.ast,
                            self.source_file.clone(),
                        );
                        if let (Some(root), Some(data)) =
                            (result.ast, self.source_file.bundled_script_summary())
                        {
                            compiler.ast.watch_parsed_nodes(start, root, data);
                        }
                        (result, Vec::new(), false)
                    } else if let Some(parsed) =
                        crate::parallel_parse::take(compiler, self, &config, code.as_text())
                    {
                        parsed
                    } else {
                        let mut errors =
                            crate::rhino_error_reporter::RecordingErrorHandler::default();
                        let mut reporter =
                            crate::rhino_error_reporter::RhinoErrorReporter::for_old_rhino(
                                &mut errors,
                            );
                        let result = ParserRunner::parse(
                            &mut compiler.ast,
                            self.source_file.clone(),
                            code.into_text(),
                            &config,
                            &mut reporter,
                        );
                        (result, errors.errors, false)
                    };
                    self.finish_parse(
                        compiler,
                        result,
                        errors,
                        from_bundled_snapshot,
                        srcinfo_annotated,
                    );
                }
                Err(error) => compiler.report(JSError::make_without_location(
                    &READ_ERROR,
                    &[self.source_file.get_name(), &error.to_string()],
                )),
            }
        }
        let root = self
            .state
            .lock()
            .unwrap()
            .ast
            .root
            .unwrap_or_else(|| IR::script(compiler));
        self.state.lock().unwrap().ast.root = Some(root);
        root.set_static_source_file(compiler, Some(self.source_file.clone()));
    }
    fn finish_parse(
        &self,
        compiler: &mut AbstractCompiler,
        result: closure_parsing::parser_runner::ParseResult,
        errors: Vec<JSError>,
        from_bundled_snapshot: bool,
        srcinfo_annotated: bool,
    ) {
        for error in errors {
            compiler.report(error);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.ast.root = result.ast;
            state.ast.from_bundled_snapshot = from_bundled_snapshot;
            state.ast.source_info_annotated = srcinfo_annotated;
            state.ast.from_typed_ast = false;
            state.ast.features = Some(result.features);
        }
        if compiler.get_options().preserves_detailed_source_info() {
            compiler.add_comments(self.source_file.get_name(), result.comments);
        }
        if let Some(url) = result.source_map_url
            && compiler.get_options().get_resolve_source_map_annotations()
        {
            if let Some(file) = crate::source_map_resolver::SourceMapResolver::extract_source_map(
                &self.source_file,
                &url.to_string_lossy(),
                compiler.get_options().get_parse_inline_source_maps(),
            ) {
                compiler.add_input_source_map(
                    self.source_file.get_name(),
                    crate::source_map_input::SourceMapInput::new(Arc::new(file)),
                );
            }
        }
    }
    // port: CompilerInput#getInputId
    pub fn get_input_id(&self) -> &InputId {
        &self.id
    }
    // port: CompilerInput#getName
    pub fn get_name(&self) -> &str {
        self.id.get_id_name()
    }
    // port: CompilerInput#getPathRelativeToClosureBase
    pub fn get_path_relative_to_closure_base(&self) -> String {
        panic!("UnsupportedOperationException")
    }
    // port: CompilerInput#getSourceFile
    pub fn get_source_file(&self) -> &SourceFile {
        &self.source_file
    }
    /// The records describe only the script loaded from the matching embedded snapshot.
    /// Parsing an override releases its cached text too, so source identity alone is insufficient.
    pub(crate) fn bundled_declarations(&self, script: NodeId) -> Option<&'static [u8]> {
        let state = self.state.lock().unwrap();
        if !state.ast.from_bundled_snapshot || state.ast.root != Some(script) {
            return None;
        }
        drop(state);
        self.source_file.bundled_declarations()
    }

    // port: CompilerInput#clearAst
    // port: CompilerInput.JsAst#clearAst
    pub fn clear_ast(&self) {
        let mut state = self.state.lock().unwrap();
        state.ast.root = None;
        state.ast.from_bundled_snapshot = false;
        state.ast.source_info_annotated = false;
        state.ast.from_typed_ast = false;
        drop(state);
        self.source_file.clear_cached_source();
    }
    // port: CompilerInput#initShadowAst
    pub fn init_shadow_ast(&self, compiler: &AbstractCompiler, shadow_script: NodeId) {
        assert!(shadow_script.is_script(compiler));
        assert!(shadow_script.get_is_in_closure_unaware_subtree(compiler));
        let mut state = self.state.lock().unwrap();
        state.ast.root = Some(shadow_script);
        state.ast.from_bundled_snapshot = false;
        state.ast.source_info_annotated = false;
        state.ast.from_typed_ast = false;
    }
    // port: CompilerInput#setCompiler
    pub fn set_compiler(&self, _compiler: &AbstractCompiler) {
        self.state.lock().unwrap().compiler = true;
    }
    // port: CompilerInput#setTypedScope
    pub fn set_typed_scope(&self, scope: Option<crate::typed_scope::TypedScope>) {
        self.state.lock().unwrap().typed_scope = scope;
    }
    // port: CompilerInput#getTypedScope
    pub fn get_typed_scope(&self) -> Option<crate::typed_scope::TypedScope> {
        self.state.lock().unwrap().typed_scope
    }
    // port: CompilerInput#CompilerInput(SourceFile, InputId)
    pub fn new_with_input_id(file: impl Into<Arc<SourceFile>>, id: InputId) -> Self {
        Self::new_with_id(file, id, false)
    }
    // port: CompilerInput#CompilerInput(SourceFile, String, boolean)
    pub fn new_with_string_id(file: impl Into<Arc<SourceFile>>, id: &str, is_extern: bool) -> Self {
        Self::new_with_id(file, InputId::new(id), is_extern)
    }
    // port: CompilerInput#addProvide
    pub fn add_provide(&self, provide: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .extra_provides
            .push(provide.into());
    }
    // port: CompilerInput#getDynamicRequires
    pub fn get_dynamic_requires(&self) -> Vec<String> {
        self.state.lock().unwrap().dynamic_requires.clone()
    }
    // port: CompilerInput#addDynamicRequire
    pub fn add_dynamic_require(&self, require: impl Into<String>) -> bool {
        let require = require.into();
        let mut data = self.state.lock().unwrap();
        if !data.dynamic_requires.contains(&require) {
            data.dynamic_requires.push(require);
            return true;
        }
        false
    }
    // port: CompilerInput#getRequireDynamicImports
    pub fn get_require_dynamic_imports(&self) -> Vec<String> {
        self.state.lock().unwrap().require_dynamic_imports.clone()
    }
    // port: CompilerInput#addRequireDynamicImports
    pub fn add_require_dynamic_imports(&self, require: impl Into<String>) {
        let require = require.into();
        let mut data = self.state.lock().unwrap();
        if !data.require_dynamic_imports.contains(&require) {
            data.require_dynamic_imports.push(require);
        }
    }
    // port: CompilerInput#setHasFullParseDependencyInfo
    pub fn set_has_full_parse_dependency_info(&self, value: bool) {
        self.state.lock().unwrap().has_full_parse_dependency_info = value;
    }
    // port: CompilerInput#getJsModuleType
    pub fn get_js_module_type(&self) -> ModuleType {
        self.state.lock().unwrap().js_module_type
    }
    // port: CompilerInput#setJsModuleType
    pub fn set_js_module_type(&self, value: ModuleType) {
        self.state.lock().unwrap().js_module_type = value;
    }
    // port: CompilerInput#getCode
    pub fn get_code(&self) -> Result<JsString, IOException> {
        self.source_file.get_code()
    }
    // port: CompilerInput#getChunk
    pub fn get_chunk(&self) -> Option<JSChunk> {
        self.state
            .lock()
            .unwrap()
            .chunk
            .as_ref()
            .and_then(Weak::upgrade)
            .map(JSChunk)
    }
    // port: CompilerInput#setChunk
    pub fn set_chunk(&self, chunk: Option<&JSChunk>) {
        let mut data = self.state.lock().unwrap();
        let previous = data.chunk.as_ref().and_then(Weak::upgrade);
        assert!(
            chunk.is_none()
                || previous.is_none()
                || Arc::ptr_eq(&chunk.unwrap().0, previous.as_ref().unwrap())
        );
        data.chunk = chunk.map(|c| Arc::downgrade(&c.0));
    }
    // port: CompilerInput#overrideChunk
    pub fn override_chunk(&self, chunk: &JSChunk) {
        self.state.lock().unwrap().chunk = Some(Arc::downgrade(&chunk.0));
    }
    // port: CompilerInput#isExtern
    pub fn is_extern(&self) -> bool {
        self.source_file.is_extern()
    }
    // port: CompilerInput#setIsExtern
    pub fn set_is_extern(&self) {
        self.source_file.set_kind(SourceKind::EXTERN);
    }
    // port: CompilerInput#getLineOffset
    pub fn get_line_offset(&self, lineno: i32) -> i32 {
        self.source_file.get_line_offset(lineno)
    }
}
impl PartialEq for CompilerInput {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for CompilerInput {}
impl Hash for CompilerInput {
    fn hash<H: Hasher>(&self, h: &mut H) {
        Arc::as_ptr(&self.0).hash(h);
    }
}
impl fmt::Debug for CompilerInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for CompilerInput {
    // port: CompilerInput#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.get_name())
    }
}
impl CompilerInput {
    // port: CompilerInput#getRequires
    pub fn get_requires(&self, compiler: &mut AbstractCompiler) -> Vec<Require> {
        {
            let state = self.state.lock().unwrap();
            if state.has_full_parse_dependency_info {
                return state.ordered_requires.clone();
            }
        }
        self.dependency_state(compiler)
            .dependencies()
            .get_requires()
            .to_vec()
    }
    // port: CompilerInput#getTypeRequires
    pub fn get_type_requires(&self, compiler: &mut AbstractCompiler) -> Vec<String> {
        self.dependency_state(compiler)
            .dependencies()
            .get_type_requires()
            .to_vec()
    }
    // port: CompilerInput#getProvides
    pub fn get_provides(&self, compiler: &mut AbstractCompiler) -> Vec<String> {
        self.dependency_state(compiler)
            .dependencies()
            .get_provides()
            .to_vec()
    }
    // port: CompilerInput#getHasExternsAnnotation
    pub fn get_has_externs_annotation(&self, compiler: &mut AbstractCompiler) -> bool {
        self.dependency_state(compiler)
            .dependencies()
            .get_has_externs_annotation()
    }
    // port: CompilerInput#getHasNoCompileAnnotation
    pub fn get_has_no_compile_annotation(&self, compiler: &mut AbstractCompiler) -> bool {
        self.dependency_state(compiler)
            .dependencies()
            .get_has_no_compile_annotation()
    }
    // port: CompilerInput#getKnownRequires
    pub fn get_known_requires(&self) -> Vec<Require> {
        let state = self.state.lock().unwrap();
        Self::concat(
            state
                .dependency_info
                .as_ref()
                .map_or(&[][..], DependencyInfo::get_requires),
            &state.extra_requires,
        )
    }
    // port: CompilerInput#getKnownRequiredSymbols
    pub fn get_known_required_symbols(&self) -> Vec<String> {
        Require::as_symbol_list(&self.get_known_requires())
    }
    // port: CompilerInput#getKnownProvides
    pub fn get_known_provides(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        Self::concat(
            state
                .dependency_info
                .as_ref()
                .map_or(&[][..], DependencyInfo::get_provides),
            &state.extra_provides,
        )
    }
    // port: CompilerInput#addOrderedRequire
    pub fn add_ordered_require(&self, require: Require) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.ordered_requires.contains(&require) {
            state.ordered_requires.push(require);
            return true;
        }
        false
    }
    // port: CompilerInput#addRequire
    pub fn add_require(&self, require: Require) {
        self.state.lock().unwrap().extra_requires.push(require);
    }
    /// Rust-only (performance divergence): precomputes regex `SimpleDependencyInfo` for uncached
    /// inputs in parallel using `std::thread::scope`, reusing one `JsFileRegexParser` per worker
    /// and replaying any diagnostics in exact input order.
    pub(crate) fn prebuild_dependency_info_parallel(
        compiler: &mut AbstractCompiler,
        inputs: &[CompilerInput],
    ) {
        if !crate::deps::js_file_regex_parser::JsFileRegexParser::is_supported()
            || !compiler.prefer_regex_parser()
        {
            return;
        }
        let mut seen = IndexSet::<CompilerInput>::default();
        let mut uncached: Vec<(CompilerInput, Option<u64>)> = Vec::new();
        for input in inputs {
            let state = input.state.lock().unwrap();
            if !state.compiler || state.dependency_info.is_some() {
                continue;
            }
            drop(state);
            // What a pipe holds is read later, where Java reads it. Combine regular-file check
            // and byte-size lookup into one `std::fs::metadata` syscall per file.
            let disk_len = if let Some(path) = input.source_file.file_read() {
                let Ok(meta) = std::fs::metadata(path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                (!input.source_file.is_zip_entry()).then_some(meta.len())
            } else {
                None
            };
            if seen.insert(input.clone()) {
                uncached.push((input.clone(), disk_len));
            }
        }
        type PrebuiltEntry = (
            SimpleDependencyInfo,
            bool,
            Vec<(crate::check_level::CheckLevel, JSError)>,
        );
        let unified_mode = crate::parallel_parse::unified_preparse_mode();
        let verify_unified = unified_mode == crate::parallel_parse::UnifiedPreparseMode::Verify;
        let mut results: Vec<Option<PrebuiltEntry>> = (0..uncached.len()).map(|_| None).collect();
        let mut precomputed_hits = 0usize;
        let mut remaining: Vec<(
            usize,
            CompilerInput,
            Option<PrebuiltEntry>,
            Option<JsString>,
        )> = Vec::new();
        let mut remaining_bytes: u64 = 0;
        let mut remaining_all_sized = true;
        for (idx, (input, disk_len)) in uncached.iter().enumerate() {
            if unified_mode != crate::parallel_parse::UnifiedPreparseMode::Off
                && !input.source_file.has_source_in_memory()
            {
                let pre = crate::parallel_parse::take_dep_info(compiler, input);
                if let Some(entry) = pre {
                    if verify_unified {
                        let code = crate::parallel_parse::get_loaded_code(compiler, input);
                        remaining.push((idx, input.clone(), Some(entry), code));
                        if let Some(len) = *disk_len {
                            remaining_bytes = remaining_bytes.saturating_add(len);
                        } else {
                            remaining_all_sized = false;
                        }
                    } else {
                        results[idx] = Some(entry);
                        precomputed_hits += 1;
                    }
                    continue;
                }
                let code = crate::parallel_parse::get_loaded_code(compiler, input);
                remaining.push((idx, input.clone(), None, code));
                if let Some(len) = *disk_len {
                    remaining_bytes = remaining_bytes.saturating_add(len);
                } else {
                    remaining_all_sized = false;
                }
            } else {
                remaining.push((idx, input.clone(), None, None));
                if let Some(len) = *disk_len {
                    remaining_bytes = remaining_bytes.saturating_add(len);
                } else {
                    remaining_all_sized = false;
                }
            }
        }
        if !remaining.is_empty() {
            let threads = if unified_mode == crate::parallel_parse::UnifiedPreparseMode::Off {
                crate::parallel_parse::parallel_thread_count(remaining.len(), 8, 8)
            } else {
                crate::parallel_parse::parallel_thread_count_for_prebuild(
                    remaining.len(),
                    remaining_bytes,
                    remaining_all_sized,
                    8,
                )
            };
            if threads < 2 && precomputed_hits == 0 {
                return;
            }
            struct RecordingErrorManager {
                errors: Vec<(crate::check_level::CheckLevel, JSError)>,
            }
            impl crate::error_handler::ErrorHandler for RecordingErrorManager {
                fn report(&mut self, level: crate::check_level::CheckLevel, error: JSError) {
                    self.errors.push((level, error));
                }
            }
            impl crate::error_manager::ErrorManager for RecordingErrorManager {
                fn generate_report(&mut self, _ast: &closure_rhino::node::Ast) {}
                fn get_error_count(&self) -> i32 {
                    0
                }
                fn get_warning_count(&self) -> i32 {
                    0
                }
                fn get_errors(&self) -> Vec<JSError> {
                    Vec::new()
                }
                fn get_warnings(&self) -> Vec<JSError> {
                    Vec::new()
                }
                fn set_typed_percent(&mut self, _typed_percent: f64) {}
                fn get_typed_percent(&self) -> f64 {
                    0.0
                }
            }
            let run_chunk = |chunk: &[(
                usize,
                CompilerInput,
                Option<PrebuiltEntry>,
                Option<JsString>,
            )],
                             loader: crate::deps::module_loader::ModuleLoader|
             -> Vec<(usize, PrebuiltEntry)> {
                let recorder = Arc::new(Mutex::new(RecordingErrorManager { errors: Vec::new() }));
                let shared: crate::deps::js_file_line_parser::SharedErrorManager = recorder.clone();
                let mut parser = crate::deps::js_file_regex_parser::JsFileRegexParser::new(shared);
                parser.set_module_loader(loader).set_include_goog_base(true);
                let mut out = Vec::with_capacity(chunk.len());
                for (idx, input, precomputed, loaded_code) in chunk {
                    if let Some((pre_info, pre_lazy, pre_errs)) = precomputed {
                        if verify_unified {
                            recorder.lock().unwrap().errors.clear();
                            let (ref_info, ref_lazy) = match input.source_file.read_source() {
                                Ok(code) => {
                                    if let Some(info) =
                                        input.source_file.bundled_dependency_info(&code)
                                    {
                                        (info, true)
                                    } else {
                                        let info = parser.parse_file(
                                            input.get_name(),
                                            input.get_name(),
                                            code.into_text(),
                                        );
                                        (info, true)
                                    }
                                }
                                Err(error) => {
                                    recorder.lock().unwrap().errors.push((
                                        crate::check_level::CheckLevel::ERROR,
                                        JSError::make_without_location(
                                            &READ_ERROR,
                                            &[input.get_name(), &error.to_string()],
                                        ),
                                    ));
                                    ((**SimpleDependencyInfo::EMPTY).clone(), false)
                                }
                            };
                            let ref_errs = std::mem::take(&mut recorder.lock().unwrap().errors);
                            assert_eq!(
                                *pre_info,
                                ref_info,
                                "CLOSURE_RS_UNIFIED_PREPARSE=verify: precomputed dep info mismatch for {}",
                                input.get_name()
                            );
                            assert_eq!(
                                *pre_lazy,
                                ref_lazy,
                                "CLOSURE_RS_UNIFIED_PREPARSE=verify: precomputed dep lazy flag mismatch for {}",
                                input.get_name()
                            );
                            assert_eq!(
                                *pre_errs,
                                ref_errs,
                                "CLOSURE_RS_UNIFIED_PREPARSE=verify: precomputed dep errors mismatch for {}",
                                input.get_name()
                            );
                        }
                        out.push((*idx, (pre_info.clone(), *pre_lazy, pre_errs.clone())));
                        continue;
                    }
                    recorder.lock().unwrap().errors.clear();
                    let (info, lazy) = if let Some(code) = loaded_code {
                        if verify_unified {
                            let disk = input
                                .source_file
                                .load_code_uncached()
                                .expect("CLOSURE_RS_UNIFIED_PREPARSE=verify: disk read failed");
                            assert_eq!(
                                *code,
                                disk,
                                "CLOSURE_RS_UNIFIED_PREPARSE=verify: shared preparse code mismatch for {}",
                                input.get_name()
                            );
                        }
                        let info =
                            parser.parse_file(input.get_name(), input.get_name(), code.clone());
                        (info, true)
                    } else {
                        match input.source_file.read_source() {
                            Ok(code) => {
                                if let Some(info) = input.source_file.bundled_dependency_info(&code)
                                {
                                    (info, true)
                                } else {
                                    let info = parser.parse_file(
                                        input.get_name(),
                                        input.get_name(),
                                        code.into_text(),
                                    );
                                    (info, true)
                                }
                            }
                            Err(error) => {
                                recorder.lock().unwrap().errors.push((
                                    crate::check_level::CheckLevel::ERROR,
                                    JSError::make_without_location(
                                        &READ_ERROR,
                                        &[input.get_name(), &error.to_string()],
                                    ),
                                ));
                                ((**SimpleDependencyInfo::EMPTY).clone(), false)
                            }
                        }
                    };
                    let errs = std::mem::take(&mut recorder.lock().unwrap().errors);
                    out.push((*idx, (info, lazy, errs)));
                }
                out
            };
            let loader = compiler.get_module_loader().clone();
            if threads < 2 {
                for (idx, entry) in run_chunk(&remaining, loader) {
                    results[idx] = Some(entry);
                }
            } else {
                let run_chunk = &run_chunk;
                let chunk_size = remaining.len().div_ceil(threads);
                let chunks_out: Vec<Vec<(usize, PrebuiltEntry)>> = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(threads);
                    for chunk in remaining.chunks(chunk_size) {
                        let on_thread = loader.clone();
                        let handle = std::thread::Builder::new()
                            .spawn_scoped(scope, move || run_chunk(chunk, on_thread));
                        // This thread does the chunk of a thread that cannot be started.
                        handles.push(handle.map_err(|_| run_chunk(chunk, loader.clone())));
                    }
                    handles
                        .into_iter()
                        .map(|chunk| chunk.map_or_else(|done| done, |h| h.join().unwrap()))
                        .collect()
                });
                for chunk in chunks_out {
                    for (idx, entry) in chunk {
                        results[idx] = Some(entry);
                    }
                }
            }
        }
        for ((input, _), entry) in uncached.into_iter().zip(results) {
            let (info, lazy, errors) = entry.unwrap();
            for (level, error) in errors {
                compiler.get_error_manager().report(level, error);
            }
            let mut state = input.state.lock().unwrap();
            if state.dependency_info.is_none() {
                state.dependency_info = Some(info);
                state.is_lazy_dependency_info = lazy;
            }
        }
    }

    // port: CompilerInput#getDependencyInfo
    pub fn get_dependency_info(&self, compiler: &mut AbstractCompiler) -> SimpleDependencyInfo {
        self.dependency_state(compiler).dependencies().clone()
    }

    pub(crate) fn ensure_dependency_info(&self, compiler: &mut AbstractCompiler) {
        drop(self.dependency_state(compiler));
    }

    /// Rust-only (performance divergence): inspect the cached info under one
    /// lock. A flag read copies nothing and a list read clones only that list.
    /// Release the lock before parsing, which can read this input again.
    fn dependency_state(
        &self,
        compiler: &mut AbstractCompiler,
    ) -> MutexGuard<'_, CompilerInputData> {
        let mut state = self.state.lock().unwrap();
        if state.dependency_info.is_none() {
            drop(state);
            let (info, lazy) = self.generate_dependency_info(compiler);
            state = self.state.lock().unwrap();
            state.dependency_info = Some(info);
            state.is_lazy_dependency_info = lazy;
        }
        if !state.extra_requires.is_empty() || !state.extra_provides.is_empty() {
            let load_flags = self.get_dependency_load_flags(compiler, state);
            state = self.state.lock().unwrap();
            let info = state.dependencies();
            let new_info = SimpleDependencyInfo::builder(self.get_name(), self.get_name())
                .set_provides(Self::concat(info.get_provides(), &state.extra_provides))
                .set_requires(Self::concat(info.get_requires(), &state.extra_requires))
                .set_type_requires(info.get_type_requires().iter().cloned())
                .set_load_flags(load_flags)
                .set_has_externs_annotation(info.get_has_externs_annotation())
                .set_has_no_compile_annotation(info.get_has_no_compile_annotation())
                .build();
            state.dependency_info = Some(new_info);
            state.is_lazy_dependency_info = false;
            state.lazy_load_flags = None;
            state.extra_requires.clear();
            state.extra_provides.clear();
        }
        state
    }
    // port: CompilerInput#generateDependencyInfo
    fn generate_dependency_info(
        &self,
        compiler: &mut AbstractCompiler,
    ) -> (SimpleDependencyInfo, bool) {
        assert!(
            self.state.lock().unwrap().compiler,
            "Expected setCompiler to be called first: {self}"
        );
        let _manager = compiler.get_shared_error_manager();
        if crate::deps::js_file_regex_parser::JsFileRegexParser::is_supported()
            && compiler.prefer_regex_parser()
        {
            let unified_mode = crate::parallel_parse::unified_preparse_mode();
            if unified_mode != crate::parallel_parse::UnifiedPreparseMode::Off
                && !self.source_file.has_source_in_memory()
            {
                if let Some((info, lazy, errs)) =
                    crate::parallel_parse::take_dep_info(compiler, self)
                {
                    if unified_mode == crate::parallel_parse::UnifiedPreparseMode::Verify {
                        let code = self
                            .source_file
                            .load_code_uncached()
                            .expect("CLOSURE_RS_UNIFIED_PREPARSE=verify: disk read failed");
                        let mut parser = crate::deps::js_file_regex_parser::JsFileRegexParser::new(
                            compiler.get_shared_error_manager(),
                        );
                        let ref_info = parser
                            .set_module_loader(compiler.get_module_loader().clone())
                            .set_include_goog_base(true)
                            .parse_file(self.get_name(), self.get_name(), code);
                        assert_eq!(
                            info,
                            ref_info,
                            "CLOSURE_RS_UNIFIED_PREPARSE=verify: precomputed dep info mismatch for {}",
                            self.get_name()
                        );
                        return (info, lazy);
                    }
                    for (level, error) in errs {
                        compiler.get_error_manager().report(level, error);
                    }
                    return (info, lazy);
                }
                if let Some(code) = crate::parallel_parse::get_loaded_code(compiler, self) {
                    if unified_mode == crate::parallel_parse::UnifiedPreparseMode::Verify {
                        let disk = self
                            .source_file
                            .load_code_uncached()
                            .expect("CLOSURE_RS_UNIFIED_PREPARSE=verify: disk read failed");
                        assert_eq!(
                            code,
                            disk,
                            "CLOSURE_RS_UNIFIED_PREPARSE=verify: shared preparse code mismatch for {}",
                            self.get_name()
                        );
                    }
                    let mut parser = crate::deps::js_file_regex_parser::JsFileRegexParser::new(
                        compiler.get_shared_error_manager(),
                    );
                    let info = parser
                        .set_module_loader(compiler.get_module_loader().clone())
                        .set_include_goog_base(true)
                        .parse_file(self.get_name(), self.get_name(), code);
                    return (info, true);
                }
            }
            match self.source_file.read_source() {
                Ok(code) => {
                    if let Some(info) = self.source_file.bundled_dependency_info(&code) {
                        return (info, true);
                    }
                    let mut parser = crate::deps::js_file_regex_parser::JsFileRegexParser::new(
                        compiler.get_shared_error_manager(),
                    );
                    let info = parser
                        .set_module_loader(compiler.get_module_loader().clone())
                        .set_include_goog_base(true)
                        .parse_file(self.get_name(), self.get_name(), code.into_text());
                    (info, true)
                }
                Err(error) => {
                    compiler.get_error_manager().report(
                        crate::check_level::CheckLevel::ERROR,
                        JSError::make_without_location(
                            &READ_ERROR,
                            &[self.get_name(), &error.to_string()],
                        ),
                    );
                    ((**SimpleDependencyInfo::EMPTY).clone(), false)
                }
            }
        } else {
            let path = self.get_path(compiler);
            let mut finder = DepsFinder::new(path);
            let root = self.get_ast_root(compiler);
            finder.visit_tree(compiler, root);
            let info = root.get_jsdoc_info(compiler);
            (
                SimpleDependencyInfo::builder("", "")
                    .set_provides(finder.provides)
                    .set_requires(finder.requires)
                    .set_type_requires(finder.type_requires)
                    .set_load_flags(sorted_flags(finder.load_flags))
                    .set_has_externs_annotation(info.as_ref().is_some_and(|i| i.is_externs()))
                    .set_has_no_compile_annotation(info.as_ref().is_some_and(|i| i.is_no_compile()))
                    .build(),
                false,
            )
        }
    }
    // port: CompilerInput#isEs6Module
    pub fn is_es6_module(&self, compiler: &mut AbstractCompiler) -> bool {
        self.dependency_state(compiler)
            .dependencies()
            .is_es6_module()
    }
    // port: CompilerInput#isGoogModule
    pub fn is_goog_module(&self, compiler: &mut AbstractCompiler) -> bool {
        self.dependency_state(compiler)
            .dependencies()
            .is_goog_module()
    }
    // port: CompilerInput#getLoadFlags
    pub fn get_load_flags(&self, compiler: &mut AbstractCompiler) -> IndexMap<String, String> {
        let state = self.dependency_state(compiler);
        self.get_dependency_load_flags(compiler, state)
    }
    // The load flags of the DependencyInfo: LazyParsedDependencyInfo#getLoadFlags when lazy.
    fn get_dependency_load_flags(
        &self,
        compiler: &mut AbstractCompiler,
        state: MutexGuard<'_, CompilerInputData>,
    ) -> IndexMap<String, String> {
        if !state.is_lazy_dependency_info {
            return state.dependencies().get_load_flags().clone();
        }
        if let Some(flags) = &state.lazy_load_flags {
            return flags.clone();
        }
        let info = state.dependencies().clone();
        drop(state);
        // generateDependencyInfo's LazyParsedDependencyInfo(info, this, compiler).
        let load_flags = LazyParsedDependencyInfo::new(info, self.clone())
            .get_load_flags(compiler)
            .clone();
        self.state.lock().unwrap().lazy_load_flags = Some(load_flags.clone());
        load_flags
    }
    // port: CompilerInput#concat
    fn concat<T: Clone + Eq + Hash>(first: &[T], second: &[T]) -> Vec<T> {
        first
            .iter()
            .chain(second)
            .cloned()
            .collect::<IndexSet<_>>()
            .into_iter()
            .collect()
    }
    // port: CompilerInput#getPath
    pub fn get_path(&self, compiler: &AbstractCompiler) -> ModulePath {
        let mut state = self.state.lock().unwrap();
        if state.module_path.is_none() {
            state.module_path = Some(compiler.get_module_loader().resolve(self.get_name()));
        }
        state.module_path.as_ref().unwrap().clone()
    }
    // port: CompilerInput#getFeatures
    pub fn get_features(&self, compiler: &mut AbstractCompiler) -> Option<FeatureSet> {
        self.get_js_ast_root(compiler);
        self.state.lock().unwrap().ast.features
    }
    /// Immutable view for DependencyInfo's borrowed getters; object equality remains CompilerInput identity.
    pub fn dependency_snapshot(
        &self,
        compiler: &mut AbstractCompiler,
    ) -> CompilerInputDependencyInfo {
        let state = self.dependency_state(compiler);
        let info = state.dependencies();
        let mut snapshot = crate::deps::simple_dependency_info::Builder::from(info);
        if state.has_full_parse_dependency_info {
            snapshot = snapshot.set_requires(state.ordered_requires.iter().cloned());
        }
        if info.get_name() != self.get_name() {
            snapshot = snapshot.set_name(self.get_name());
        }
        CompilerInputDependencyInfo {
            input: self.clone(),
            info: Arc::new(snapshot.build()),
        }
    }
}
pub(crate) fn sorted_flags(flags: IndexMap<String, String>) -> IndexMap<String, String> {
    let mut entries: Vec<_> = flags.into_iter().collect();
    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    entries.into_iter().collect()
}
struct DepsFinder {
    load_flags: IndexMap<String, String>,
    provides: Vec<String>,
    requires: Vec<Require>,
    type_requires: Vec<String>,
    module_path: ModulePath,
}
impl DepsFinder {
    // port: CompilerInput.DepsFinder#DepsFinder
    fn new(module_path: ModulePath) -> Self {
        Self {
            load_flags: IndexMap::<_, _>::default(),
            provides: vec![],
            requires: vec![],
            type_requires: vec![],
            module_path,
        }
    }
    // port: CompilerInput.DepsFinder#visitTree
    fn visit_tree(&mut self, compiler: &AbstractCompiler, n: NodeId) {
        if let Some(record) =
            compiler.parsed_script_record_with_generated::<BundledScript>(n, SnapshotUse::Syntax)
            && !record.data.may_have_module_syntax
        {
            // Rust-only (performance divergence): an unchanged bundled extern script without calls
            // and modules gives nothing below the SCRIPT but in the statements appended to it
            // (DeclaredGlobalExternsOnWindow appends no call either).
            self.visit_script_node(compiler, n);
            let mut statement = record.rest;
            while let Some(s) = statement {
                self.visit_subtree(compiler, s, Some(n));
                statement = s.get_next(compiler);
            }
        } else {
            self.visit_subtree(compiler, n, None);
        }
        assert!(n.is_script(compiler));
        if let Some(ObjectProp::Opaque(features)) = n.get_feature_set(compiler) {
            let features = features.as_any().downcast_ref::<FeatureSet>().unwrap();
            let version = features.version();
            if version != "es3" {
                self.load_flags.insert("lang".into(), version.into());
            }
        }
    }
    // port: CompilerInput.DepsFinder#visitSubtree
    /// The SCRIPT case of the Java method.
    fn visit_script_node(&mut self, ast: &Ast, n: NodeId) {
        if n.get_jsdoc_info(ast)
            .is_some_and(|info| info.is_provide_goog())
        {
            self.provides.push("goog".into());
        }
    }
    // port: CompilerInput.DepsFinder#visitSubtree
    fn visit_subtree(
        &mut self,
        compiler: &AbstractCompiler,
        mut n: NodeId,
        parent: Option<NodeId>,
    ) {
        match n.get_token(compiler) {
            Token::CALL => {
                if n.has_two_children(compiler)
                    && n.get_first_child(compiler).unwrap().is_get_prop(compiler)
                    && n.get_first_first_child(compiler)
                        .unwrap()
                        .matches_name(compiler, "goog")
                {
                    if !self.requires.contains(Require::BASE) {
                        self.requires.push((**Require::BASE).clone());
                    }
                    let callee = n.get_first_child(compiler).unwrap();
                    let argument = n.get_last_child(compiler).unwrap();
                    match callee.get_string(compiler).to_string_lossy().as_str() {
                        "module" | "provide" => {
                            if callee.get_string_ref(compiler) == "module"
                                && parent.unwrap().is_expr_result(compiler)
                                && parent
                                    .unwrap()
                                    .get_parent(compiler)
                                    .unwrap()
                                    .is_module_body(compiler)
                            {
                                self.load_flags.insert("module".into(), "goog".into());
                            }
                            if !argument.is_string_lit(compiler) {
                                return;
                            }
                            self.provides
                                .push(argument.get_string(compiler).to_string_lossy());
                            return;
                        }
                        "require" => {
                            if !argument.is_string_lit(compiler) {
                                return;
                            }
                            self.requires.push(Require::goog_require_symbol(
                                &argument.get_string(compiler).to_string_lossy(),
                            ));
                            return;
                        }
                        "requireType" | "forwardDeclare" => {
                            if !argument.is_string_lit(compiler) {
                                return;
                            }
                            self.type_requires
                                .push(argument.get_string(compiler).to_string_lossy());
                            return;
                        }
                        "loadModule" => {
                            assert!(
                                !argument.is_string_lit(compiler),
                                "Unsupported parse of goog.loadModule with string literal"
                            );
                            n = argument.get_last_child(compiler).unwrap();
                        }
                        "declareModuleId" => {
                            if !argument.is_string_lit(compiler) {
                                return;
                            }
                            self.provides
                                .push(argument.get_string(compiler).to_string_lossy());
                        }
                        _ => return,
                    }
                }
            }
            Token::MODULE_BODY => {
                if !parent
                    .unwrap()
                    .get_boolean_prop(compiler, Prop::GOOG_MODULE)
                {
                    self.provides.push(self.module_path.to_module_name());
                    self.load_flags.insert("module".into(), "es6".into());
                }
            }
            Token::IMPORT => {
                self.visit_es6_module_name(compiler, n.get_last_child(compiler).unwrap(), n);
                return;
            }
            Token::EXPORT => {
                if crate::node_util::NodeUtil::is_export_from(compiler, n) {
                    self.visit_es6_module_name(compiler, n.get_last_child(compiler).unwrap(), n);
                }
                return;
            }
            Token::EXPR_RESULT
            | Token::CONST
            | Token::LET
            | Token::VAR
            | Token::BLOCK
            | Token::NAME
            | Token::DESTRUCTURING_LHS => {}
            Token::SCRIPT => self.visit_script_node(compiler, n),
            _ => return,
        }
        for child in n.children(compiler) {
            self.visit_subtree(compiler, child, Some(n));
        }
    }
    // port: CompilerInput.DepsFinder#visitEs6ModuleName
    fn visit_es6_module_name(&mut self, compiler: &AbstractCompiler, n: NodeId, parent: NodeId) {
        assert!(n.is_string_lit(compiler));
        assert!(parent.is_export(compiler) || parent.is_import(compiler));
        let module_name = n.get_string(compiler).to_string_lossy();
        if let Some(symbol) = module_name.strip_prefix("goog:") {
            self.requires.push(Require::goog_require_symbol(symbol));
            return;
        }
        let imported_module = self
            .module_path
            .resolve_js_module(
                &module_name,
                Some(&self.module_path.to_string()),
                n.get_lineno(compiler),
                n.get_charno(compiler),
            )
            .unwrap_or_else(|| self.module_path.resolve_module_as_path(&module_name));
        self.requires.push(Require::es6_import(
            &imported_module.to_module_name(),
            &module_name,
        ));
    }
}
#[derive(Clone, Debug)]
pub struct CompilerInputDependencyInfo {
    pub input: CompilerInput,
    // Rust-only (performance divergence): sorting copies a snapshot per
    // dependency edge. Its fields are immutable even if the input changes.
    info: Arc<SimpleDependencyInfo>,
}
impl PartialEq for CompilerInputDependencyInfo {
    fn eq(&self, other: &Self) -> bool {
        self.input == other.input
    }
}
impl Eq for CompilerInputDependencyInfo {}
impl Hash for CompilerInputDependencyInfo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.input.hash(state);
    }
}
impl DependencyInfo for CompilerInputDependencyInfo {
    fn get_name(&self) -> &str {
        self.input.get_name()
    }
    fn get_path_relative_to_closure_base(&self) -> &str {
        panic!("UnsupportedOperationException")
    }
    fn get_provides(&self) -> &[String] {
        self.info.get_provides()
    }
    fn get_requires(&self) -> &[Require] {
        self.info.get_requires()
    }
    fn get_type_requires(&self) -> &[String] {
        self.info.get_type_requires()
    }
    fn get_load_flags(&self) -> &IndexMap<String, String> {
        self.info.get_load_flags()
    }
    fn get_has_externs_annotation(&self) -> bool {
        self.info.get_has_externs_annotation()
    }
    fn get_has_no_compile_annotation(&self) -> bool {
        self.info.get_has_no_compile_annotation()
    }
}
