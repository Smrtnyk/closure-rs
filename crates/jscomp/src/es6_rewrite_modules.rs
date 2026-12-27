/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2014 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/Es6RewriteModules.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Rewrites a ES6 module into a form that can be safely concatenated. Note that we treat a file as
//! an ES6 module if it has at least one import or export statement.
//!
//! Also rewrites any goog.{require,requireType,forwardDeclare,goog.module.get} calls that are
//! either in an ES module or of an ES module using goog.declareModuleId.
#![allow(clippy::needless_return, clippy::needless_late_init)] // Preserve Java statement order.
use crate::{
    abstract_compiler::AbstractCompiler,
    ast_factory::AstFactory,
    closure_primitive_errors::{
        INVALID_CLOSURE_CALL_SCOPE_ERROR, INVALID_DESTRUCTURING_FORWARD_DECLARE,
        INVALID_GET_NAMESPACE, INVALID_REQUIRE_NAMESPACE, MISSING_MODULE_OR_PROVIDE,
        MODULE_USES_GOOG_MODULE_GET,
    },
    closure_rewrite_module::{ClosureRewriteModule, ILLEGAL_MODULE_RENAMING_CONFLICT},
    compiler_options::ChunkOutputType,
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    es6_rename_type_references::{Es6RenameTypeReferences, RenameTable},
    focused_traversal::{Focused, FocusedCallback, PathMarks},
    gather_getter_and_setter_properties::GatherGetterAndSetterProperties,
    js_error::JSError,
    module_renaming::{GlobalTypedScope, GlobalizedModuleName, ModuleRenaming},
    modules::{
        binding::Binding,
        module::Module,
        module_map::ModuleMap,
        module_metadata_map::{ModuleMetadata, ModuleMetadataMap, ModuleType},
    },
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    preprocessor_symbol_table::PreprocessorSymbolTable,
    transpilation_util,
    typed_scope::TypedScope,
};
use closure_jstype::{TypeId, js_type_native::JSTypeNative};
use closure_parsing::parser::feature_set::Feature;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupSet};
use closure_rhino::node::SnapshotUse;
use closure_rhino::{
    check_argument, check_not_null, check_state,
    js_string::JsString,
    js_type_expression::JSTypeExpression,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId, TokenSet, WatchedName},
    qualified_name::QualifiedName,
    token::Token,
};
use std::sync::{Arc, LazyLock, Mutex};

// port: Es6RewriteModules#LHS_OF_GOOG_REQUIRE_MUST_BE_CONST
pub static LHS_OF_GOOG_REQUIRE_MUST_BE_CONST: DiagnosticType = DiagnosticType::error(
    "JSC_LHS_OF_GOOG_REQUIRE_MUST_BE_CONST",
    "The left side of a goog.require() or goog.requireType() must use ''const'' (not ''let'' or ''var'')",
);

// port: Es6RewriteModules#REQUIRE_TYPE_FOR_ES6_SHOULD_BE_CONST
pub static REQUIRE_TYPE_FOR_ES6_SHOULD_BE_CONST: DiagnosticType = DiagnosticType::error(
    "JSC_REQUIRE_TYPE_FOR_ES6_SHOULD_BE_CONST",
    "goog.requireType alias for ES6 module should be const.",
);

// port: Es6RewriteModules#FORWARD_DECLARE_FOR_ES6_SHOULD_BE_CONST
pub static FORWARD_DECLARE_FOR_ES6_SHOULD_BE_CONST: DiagnosticType = DiagnosticType::error(
    "JSC_FORWARD_DECLARE_FOR_ES6_SHOULD_BE_CONST",
    "goog.forwardDeclare alias for ES6 module should be const.",
);

// port: Es6RewriteModules#SHOULD_IMPORT_ES6_MODULE
pub static SHOULD_IMPORT_ES6_MODULE: DiagnosticType = DiagnosticType::warning(
    "JSC_SHOULD_IMPORT_ES6_MODULE",
    "ES6 modules should import other ES6 modules rather than goog.require them.",
);

// port: Es6RewriteModules#GOOG_REQUIRE
static GOOG_REQUIRE: LazyLock<QualifiedName> = LazyLock::new(|| QualifiedName::of("goog.require"));
// port: Es6RewriteModules#GOOG_REQUIRETYPE
static GOOG_REQUIRETYPE: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.requireType"));
// port: Es6RewriteModules#GOOG_MODULE_GET
static GOOG_MODULE_GET: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.module.get"));
// port: Es6RewriteModules#GOOG_FORWARDDECLARE
static GOOG_FORWARDDECLARE: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.forwardDeclare"));
// port: Es6RewriteModules#GOOG_DECLAREMODULEID
static GOOG_DECLAREMODULEID: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.declareModuleId"));

/// Rust-only: Guava `Splitter.on(".")` (`DOT_SPLITTER`), with `limit(n)` when `limit > 0`, on
/// UTF-16 code units.
fn dot_splitter_split_to_list(name: &JsString, limit: usize) -> Vec<JsString> {
    let mut result = Vec::new();
    let mut start = 0usize;
    loop {
        if limit > 0 && result.len() + 1 == limit {
            result.push(name.substring_from(start));
            return result;
        }
        let index = name.index_of_from(".", start as i32);
        if index < 0 {
            result.push(name.substring_from(start));
            return result;
        }
        result.push(name.substring(start, index as usize));
        start = index as usize + 1;
    }
}

/// Rust-only: Java's `"" + s` for a nullable string.
fn string_value_of(s: Option<&str>) -> &str {
    s.unwrap_or("null")
}

/// Rewrites a ES6 module into a form that can be safely concatenated.
// port: Es6RewriteModules
pub struct Es6RewriteModules {
    ast_factory: AstFactory,
    unknown_type: Option<TypeId>,

    preprocessor_symbol_table: Option<Arc<Mutex<PreprocessorSymbolTable>>>,

    /// Local variable names that were goog.require'd to qualified name we need to line.
    ///
    /// We need to inline all required names since there are certain well-known Closure symbols
    /// (like goog.asserts) that later stages of the compiler check for and cannot handle aliases.
    // TODO(johnplaisted): This is actually incorrect if the require'd thing is mutated. But we need
    // it so that things like goog.asserts work. Mutated closure symbols are a lot rarer than
    // needing to use asserts and the like. Until there's a better solution to finding aliases of
    // well known symbols we have to inline anything that is require'd.
    names_to_inline_by_alias: IndexMap<JsString, GlobalizedModuleName>,

    typedefs: IndexSet<JsString>,

    module_metadata_map: Arc<ModuleMetadataMap>,
    module_map: Option<Arc<ModuleMap>>,
    global_typed_scope: Option<TypedScope>,
    chunk_output_type: ChunkOutputType,
    /// Rust-only (performance divergence): true iff at least one ES6 module declared a Closure
    /// namespace; when false, `RewriteRequiresForEs6Modules` can never match any call.
    has_es6_goog_namespace: bool,
    /// Rust-only (performance divergence): see `should_traverse_script`.
    top_level_only: TopLevelMode,
    /// Rust-only (performance divergence): getter property names added by `add_getter_export`
    /// during this pass and whether any ES6 module renamed `"Object"` (which could alter
    /// `Object.defineProperty` / `Object.defineProperties` / `Object.create` detection).
    added_getter_names: Vec<JsString>,
    renamed_object: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopLevelMode {
    Off,
    On,
    Verify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipGettersMode {
    Off,
    On,
    Verify,
}

/// Rust-only (performance divergence): controls skipping/incremental update of
/// `GatherGetterAndSetterProperties::update` at the end of `Es6RewriteModules::process`
/// (`CLOSURE_RS_ES6_SKIP_GETTERS=off|verify`).
static SKIP_GETTERS_MODE: LazyLock<SkipGettersMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_ES6_SKIP_GETTERS").as_deref() {
            Ok("off") => SkipGettersMode::Off,
            Ok("verify") => SkipGettersMode::Verify,
            _ => SkipGettersMode::On,
        },
    );

/// `CLOSURE_RS_ES6_MODULES_TOP_LEVEL=off` traverses every module; `=verify` traverses them and
/// checks that every import and export is at the top level of a module body.
static TOP_LEVEL_MODE: LazyLock<TopLevelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_ES6_MODULES_TOP_LEVEL").as_deref() {
            Ok("off") => TopLevelMode::Off,
            Ok("verify") => TopLevelMode::Verify,
            _ => TopLevelMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_ES6_DIRECT_RENAME=off` runs `RenameGlobalVars`
/// through `Focused` + `NodeTraversal` + `SyntacticScopeCreator` instead of the direct
/// scope-tracking `&mut AbstractCompiler` walker.
static DIRECT_RENAME_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_ES6_DIRECT_RENAME").as_deref() != Ok("off"));

/// Rust-only (performance divergence): shared immutable `@const` `JSDocInfo`s attached to every
/// rewritten ES module's exports object and non-mutated export assignments.
static MODULE_VAR_CONST_JSDOC: LazyLock<Option<Arc<JSDocInfo>>> = LazyLock::new(|| {
    let mut builder = JSDocInfo::builder();
    builder.record_constancy();
    builder.build()
});

static EXPORT_ASSIGN_CONST_JSDOC: LazyLock<Option<Arc<JSDocInfo>>> = LazyLock::new(|| {
    let mut builder = JSDocInfo::builder();
    builder.parse_documentation();
    builder.record_constancy();
    builder.build()
});

static ARGUMENTS_JS_STRING: LazyLock<JsString> = LazyLock::new(|| JsString::from("arguments"));

/// Rust-only (performance divergence): scoped shadow-name stack paired with a 64-bit Bloom mask
/// so non-shadowed candidate names reject in O(1) without scanning the vector.
#[derive(Default)]
struct ShadowStack {
    names: Vec<JsString>,
    mask: u64,
}

impl ShadowStack {
    #[inline]
    fn mark(&self) -> (usize, u64) {
        (self.names.len(), self.mask)
    }

    #[inline]
    fn truncate(&mut self, mark: (usize, u64)) {
        self.names.truncate(mark.0);
        self.mask = mark.1;
    }

    #[inline]
    fn push(&mut self, name: JsString, bit: u64) {
        self.names.push(name);
        self.mask |= bit;
    }

    #[inline]
    fn contains(&self, name: &JsString, bit: u64) -> bool {
        (self.mask & bit) != 0 && self.names.iter().any(|s| s == name)
    }
}

impl Es6RewriteModules {
    /// Creates a new Es6RewriteModules instance which can be used to rewrite ES6 modules to a
    /// concatenable form.
    // port: Es6RewriteModules#Es6RewriteModules(AbstractCompiler,ModuleMetadataMap,ModuleMap,PreprocessorSymbolTable,TypedScope)
    pub fn new(
        compiler: &mut AbstractCompiler,
        module_metadata_map: Option<Arc<ModuleMetadataMap>>,
        module_map: Option<Arc<ModuleMap>>,
        preprocessor_symbol_table: Option<Arc<Mutex<PreprocessorSymbolTable>>>,
        global_typed_scope: Option<TypedScope>,
    ) -> Self {
        Self::new_with_chunk_output_type(
            compiler,
            module_metadata_map,
            module_map,
            preprocessor_symbol_table,
            global_typed_scope,
            ChunkOutputType::GLOBAL_NAMESPACE,
        )
    }

    /// Creates a new Es6RewriteModules instance which can be used to rewrite ES6 modules to a
    /// concatenable form.
    // port: Es6RewriteModules#Es6RewriteModules(AbstractCompiler,ModuleMetadataMap,ModuleMap,PreprocessorSymbolTable,TypedScope,ChunkOutputType)
    pub fn new_with_chunk_output_type(
        compiler: &mut AbstractCompiler,
        module_metadata_map: Option<Arc<ModuleMetadataMap>>,
        module_map: Option<Arc<ModuleMap>>,
        preprocessor_symbol_table: Option<Arc<Mutex<PreprocessorSymbolTable>>>,
        global_typed_scope: Option<TypedScope>,
        chunk_output_type: ChunkOutputType,
    ) -> Self {
        let module_metadata_map = check_not_null!(module_metadata_map);
        let ast_factory = compiler.create_ast_factory();
        let unknown_type = if ast_factory.is_adding_types() {
            Some(
                compiler
                    .get_type_registry()
                    .get_native_type(JSTypeNative::UNKNOWN_TYPE),
            )
        } else {
            None
        };
        Self {
            ast_factory,
            unknown_type,
            preprocessor_symbol_table,
            names_to_inline_by_alias: IndexMap::<_, _>::default(),
            typedefs: IndexSet::<_>::default(),
            module_metadata_map,
            module_map,
            global_typed_scope,
            chunk_output_type,
            has_es6_goog_namespace: false,
            top_level_only: TopLevelMode::Off,
            added_getter_names: Vec::new(),
            renamed_object: false,
        }
    }

    /// Return whether or not the given script node represents an ES6 module file.
    // port: Es6RewriteModules#isEs6ModuleRoot
    pub fn is_es6_module_root(ast: &Ast, script_node: NodeId) -> bool {
        check_argument!(script_node.is_script(ast), "%s", script_node.to_string(ast));
        if script_node.get_boolean_prop(ast, NodeId::GOOG_MODULE) {
            return false;
        }
        script_node.has_children(ast)
            && script_node
                .get_first_child(ast)
                .unwrap()
                .is_module_body(ast)
    }

    // port: Es6RewriteModules#clearPerFileState
    fn clear_per_file_state(&mut self) {
        self.typedefs = IndexSet::<_>::default();
        self.names_to_inline_by_alias = IndexMap::<_, _>::default();
    }

    /// Rust-only: Java's `moduleMap.getModule(ModulePath)` on the non-null module map.
    fn get_module(&self, path: &crate::deps::module_loader::ModulePath) -> Option<Arc<Module>> {
        self.module_map
            .as_ref()
            .expect("java.lang.NullPointerException")
            .get_module_by_path(path)
            .cloned()
    }

    // port: Es6RewriteModules#maybeWarnExternModule
    fn maybe_warn_extern_module(&self, t: &mut NodeTraversal<'_>, n: NodeId, parent: NodeId) {
        check_state!(parent.is_module_body(t));
        if parent.is_from_externs(t)
            && !NodeUtil::is_from_type_summary(t, parent.get_parent(t).unwrap())
        {
            t.report(
                n,
                &transpilation_util::CANNOT_CONVERT_YET,
                &["ES6 modules in externs"],
            );
        }
    }

    // port: Es6RewriteModules#visitImport
    fn visit_import(&mut self, t: &mut NodeTraversal<'_>, import_decl: NodeId, parent: NodeId) {
        check_argument!(parent.is_module_body(t), "%s", parent.to_string(t));
        let import_name = import_decl.get_last_child(t).unwrap().get_string(t);
        let is_namespace_import = import_name.starts_with("goog:");
        if is_namespace_import {
            // Allow importing Closure namespace objects (e.g. from goog.provide or goog.module) as
            //   import ... from 'goog:my.ns.Object'.
            let namespace = import_name.substring_from("goog:".len());
            let m = self
                .module_metadata_map
                .get_modules_by_goog_namespace()
                .get(&namespace)
                .cloned();

            match m {
                None => {
                    t.report(
                        import_decl,
                        &MISSING_MODULE_OR_PROVIDE,
                        &[&namespace.to_string()],
                    );
                }
                Some(m) => {
                    check_state!(m.is_es6_module() || m.is_goog_module() || m.is_goog_provide());
                }
            }
        } else {
            let input = t.get_input().unwrap().clone();
            let path = input.get_path(t.get_compiler());
            let import_name_str = import_name.to_string_lossy();
            let source_file_name = import_decl.get_source_file_name(t);
            let lineno = import_decl.get_lineno(t);
            let charno = import_decl.get_charno(t);
            let mut module_path = path.resolve_js_module(
                &import_name_str,
                source_file_name.as_deref(),
                lineno,
                charno,
            );
            // The module loader reported to the compiler (its ErrorHandler) during the resolution.
            t.get_compiler().flush_module_errors();
            if module_path.is_none() {
                // The module loader issues an error
                // Fall back to assuming the module is a file path
                module_path = Some(path.resolve_module_as_path(&import_name_str));
            }

            let last_child = import_decl.get_last_child(t).unwrap();
            self.maybe_add_imported_file_reference_to_symbol_table(
                t.get_compiler(),
                last_child,
                &module_path.unwrap().to_string(),
            );
            // TODO(johnplaisted): Use ModuleMetadata to ensure the path required is CommonJs or
            // ES6 and if not give a better error.
        }

        let mut child = import_decl.get_first_child(t);
        while let Some(c) = child {
            if c.is_import_specs(t) {
                let mut grand_child = c.get_first_child(t);
                while let Some(gc) = grand_child {
                    let source_name = t.get_source_name();
                    let first = gc.get_first_child(t).unwrap();
                    self.maybe_add_alias_to_symbol_table(t, first, source_name.as_deref());
                    check_state!(gc.has_two_children(t));
                    grand_child = gc.get_next(t);
                }
            } else if c.is_import_star(t) {
                // import * as ns from "mod"
                let source_name = t.get_source_name();
                self.maybe_add_alias_to_symbol_table(t, c, source_name.as_deref());
            }
            child = c.get_next(t);
        }

        import_decl.detach(t);
        t.report_code_change();
    }

    // port: Es6RewriteModules#visitExport
    fn visit_export(&mut self, t: &mut NodeTraversal<'_>, export: NodeId, parent: NodeId) {
        check_argument!(parent.is_module_body(t), "%s", parent.to_string(t));
        if export.get_boolean_prop(t, NodeId::EXPORT_DEFAULT) {
            // export default

            // If the thing being exported is a class or function that has a name,
            // extract it from the export statement, so that it can be referenced
            // from within the module.
            //
            //   export default class X {} -> class X {}; ... moduleName.default = X;
            //   export default function X() {} -> function X() {}; ... moduleName.default = X;
            //
            // Otherwise, create a local variable for it and export that.
            //
            //   export default 'someExpression'
            //     ->
            //   var $jscompDefaultExport = 'someExpression';
            //   ...
            //   moduleName.default = $jscompDefaultExport;
            let child = export.get_first_child(t).unwrap();
            let mut name = None;

            if child.is_function(t) || child.is_class(t) {
                name = NodeUtil::get_name(t, child);
            }

            if name.is_some() {
                let decl = child.detach(t);
                export.replace_with(t, decl);
            } else {
                let removed = export.remove_first_child(t).unwrap();
                let var = self
                    .ast_factory
                    .create_single_var_name_declaration_with_value(
                        t.get_compiler(),
                        ModuleRenaming::DEFAULT_EXPORT_VAR_PREFIX,
                        removed,
                    );
                let info = child.get_jsdoc_info(t);
                var.set_jsdoc_info(t, info);
                child.set_jsdoc_info(t, None);
                var.srcref_tree_if_missing(t, export);
                export.replace_with(t, var);
            }
            t.report_code_change();
        } else if export.get_boolean_prop(t, NodeId::EXPORT_ALL_FROM)
            || export.has_two_children(t)
            || export.get_first_child(t).unwrap().is_export_specs(t)
        {
            //   export * from 'moduleIdentifier';
            //   export {x, y as z} from 'moduleIdentifier';
            //   export {Foo};
            export.detach(t);
            t.report_code_change();
        } else {
            self.visit_export_declaration(t, export);
        }
    }

    // port: Es6RewriteModules#visitExportNameDeclaration
    fn visit_export_name_declaration(&mut self, ast: &mut Ast, declaration: NodeId) {
        if declaration
            .get_jsdoc_info(ast)
            .is_some_and(|info| info.has_typedef_type())
        {
            //    export var Foo;
            //    export let {a, b:[c,d]} = {};
            let typedefs = &mut self.typedefs;
            NodeUtil::visit_lhs_nodes_in_node(ast, declaration, &mut |ast: &mut Ast, lhs| {
                typedefs.insert(lhs.get_string(ast));
            });
        }
    }

    // port: Es6RewriteModules#visitExportDeclaration
    fn visit_export_declaration(&mut self, t: &mut NodeTraversal<'_>, export: NodeId) {
        //    export var Foo;
        //    export function Foo() {}
        // etc.
        let declaration = export.get_first_child(t).unwrap();

        if NodeUtil::is_name_declaration(t, Some(declaration)) {
            self.visit_export_name_declaration(t, declaration);
        }

        let detached = declaration.detach(t);
        export.replace_with(t, detached);
        t.report_code_change();
    }

    // port: Es6RewriteModules#inlineModuleToGlobalScope
    fn inline_module_to_global_scope(&self, ast: &mut Ast, module_node: NodeId) {
        check_state!(module_node.is_module_body(ast));
        let script_node = module_node.get_parent(ast).unwrap();
        module_node.detach(ast);
        let children = module_node.remove_children(ast);
        script_node.add_children_to_front(ast, children);
    }

    // port: Es6RewriteModules#visitScript
    fn visit_script(&mut self, t: &mut NodeTraversal<'_>, script: NodeId) {
        let module_body = script.get_first_child(t).unwrap();
        // TypedScopeCreator sets the module object type on the MODULE_BODY during type checking.
        let module_object_type = AstFactory::type_node(module_body);
        self.inline_module_to_global_scope(t, module_body);

        ClosureRewriteModule::check_and_set_strict_mode_directive(t, script);

        let input = t.get_input().unwrap().clone();
        let path = input.get_path(t.get_compiler());
        let this_module = self
            .get_module(&path)
            .expect("java.lang.NullPointerException");
        let qualified_name = ModuleRenaming::get_global_name(
            t,
            this_module.metadata(),
            /* googNamespace= */ None,
        );
        check_state!(
            qualified_name.is_simple(t),
            "Unexpected qualified name %s",
            qualified_name.join(t).to_string_lossy()
        );
        let module_name = qualified_name.get_root(t);

        let module_var =
            self.create_exports_object(&module_name, t, script, module_object_type, &this_module);

        // Rename vars to not conflict in global scope.
        let (saw_goog, renamed_obj) = {
            let mut renamer = RenameGlobalVars::new(self, this_module.clone(), script);
            if *DIRECT_RENAME_ENABLED
                && self.preprocessor_symbol_table.is_none()
                && !t.get_compiler().has_seen_name(WatchedName::Goog)
                && t.get_compiler()
                    .get_options()
                    .get_synthetic_block_start_marker()
                    .is_none()
            {
                renamer.walk_script_direct(t.get_compiler(), script, Some(input.clone()));
                let renamed_obj = renamer.candidate_names.contains(&JsString::from("Object"));
                (renamer.saw_goog, renamed_obj)
            } else {
                NodeTraversal::traverse(t.get_compiler(), script, &mut Focused::new(&mut renamer));
                (renamer.saw_goog, true)
            }
        };
        if renamed_obj {
            self.renamed_object = true;
        }

        // Rename the exports object to something we can reference later.
        let first = module_var.get_first_child(t).unwrap();
        let module_is_goog = module_name == "goog";
        first.set_string(t, module_name);
        if t.get_compiler()
            .get_options()
            .preserves_detailed_source_info()
        {
            module_var.make_non_indexable_recursive(t);
        }
        self.declare_global_variable(first, t);

        // rewriteRequires is here (rather than being part of the main visit() method, because we
        // only want to rewrite the requires if this is an ES6 module. Note that we also want to do
        // this AFTER renaming all module scoped vars in the event that something that is
        // goog.require'd is a global, unqualified name (e.g. if "goog.provide('foo')" exists, we
        // don't want to rewrite "const foo = goog.require('foo')" to "const foo = foo". If we
        // rewrite our module scoped names first then we'll rewrite to
        // "const foo$module$fudge = goog.require('foo')", then to "const foo$module$fudge = foo".
        // Rust-only (performance divergence): skip both rewriteRequires passes when the script
        // contains no `goog` name reference at all (pure ES6 modules).
        if saw_goog || module_is_goog {
            self.rewrite_requires(t.get_compiler(), script);
        }

        t.report_code_change();
    }

    // port: Es6RewriteModules#createExportsObject
    fn create_exports_object(
        &mut self,
        module_name: &JsString,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        module_object_type: crate::ast_factory::Type,
        this_module: &Arc<Module>,
    ) -> NodeId {
        let module_object = self.ast_factory.create_object_lit_with_type(
            t.get_compiler(),
            module_object_type.clone(),
            &[],
        );
        // Going to get renamed by RenameGlobalVars, so the name we choose here doesn't matter as
        // long as it doesn't collide with an existing variable. (We can't use `moduleName` since
        // then RenameGlobalVars will rename all references to `moduleName` incorrectly). We'll fix
        // the name in visitScript after the global renaming to ensure it has a name that is
        // deterministic from the path.
        //
        // So after this method we'll have:
        // var $jscomp$tmp$exports$module$name = {};
        // module$name.exportName = localName;
        //
        // After RenameGlobalVars:
        // var $jscomp$tmp$exports$module$nameglobalized = {};
        // module$name.exportName = localName$globalized;
        //
        // After visitScript:
        // var module$name = {};
        // module$name.exportName = localName$globalized;
        let module_var = self
            .ast_factory
            .create_single_var_name_declaration_with_value(
                t.get_compiler(),
                "$jscomp$tmp$exports$module$name",
                module_object,
            );
        let first = module_var.get_first_child(t).unwrap();
        first.put_boolean_prop(t, NodeId::MODULE_EXPORT, true);
        // TODO(b/144593112): Stop adding JSDoc when this pass moves to always be after
        // typechecking.
        module_var.set_jsdoc_info(t, MODULE_VAR_CONST_JSDOC.clone());
        first.set_declared_constant_var(t, true);
        let module_var_srcref = module_var.srcref_tree_if_missing(t, script);
        script.add_child_to_back(t, module_var_srcref);

        for (exported_name, binding) in this_module.namespace() {
            let node_for_source_info = binding.source_node();
            let mutated = binding.is_mutated();
            let bound_variable_qualified_name =
                ModuleRenaming::get_global_name_of_binding(t, binding);
            check_state!(
                bound_variable_qualified_name.is_simple(t),
                "unexpected qualified name: %s",
                bound_variable_qualified_name.join(t).to_string_lossy()
            );
            let bound_variable_name = bound_variable_qualified_name.get_root(t);

            let name = self.ast_factory.create_name(
                t.get_compiler(),
                module_name.clone(),
                module_object_type.clone(),
            );
            let get_prop = self.ast_factory.create_get_prop_without_color(
                t.get_compiler(),
                name,
                exported_name.clone(),
            );
            get_prop.put_boolean_prop(t, NodeId::MODULE_EXPORT, true);

            if self.typedefs.contains(exported_name) {
                // /** @typedef {foo} */
                // moduleName.foo;
                let mut builder = JSDocInfo::builder();
                builder.parse_documentation();
                let string = self
                    .ast_factory
                    .create_string(t.get_compiler(), exported_name.clone())
                    .srcref(t, node_for_source_info.unwrap());
                let type_expr = JSTypeExpression::new(
                    string,
                    string_value_of(script.get_source_file_name(t).as_deref()),
                );
                builder.record_typedef(Some(Arc::new(type_expr)));
                let info = builder.build();
                get_prop.set_jsdoc_info(t, info);
                let expr_result = self
                    .ast_factory
                    .expr_result(t.get_compiler(), get_prop)
                    .srcref_tree_if_missing(t, node_for_source_info.unwrap());
                script.add_child_to_back(t, expr_result);
            } else if mutated {
                let global_export_name = self.ast_factory.create_name(
                    t.get_compiler(),
                    bound_variable_name,
                    AstFactory::type_node(get_prop),
                );
                self.add_getter_export(
                    t.get_compiler(),
                    script,
                    node_for_source_info.unwrap(),
                    module_object,
                    exported_name,
                    global_export_name,
                );
                let current_script = t.get_current_script().unwrap();
                NodeUtil::add_feature_to_script(t.get_compiler(), current_script, Feature::GETTER);
            } else {
                // Avoid the extra complexity of using getters when the property isn't mutated.
                // exports.foo = foo;
                let rhs = self.ast_factory.create_name(
                    t.get_compiler(),
                    bound_variable_name,
                    AstFactory::type_node(get_prop),
                );
                let assign = self
                    .ast_factory
                    .create_assign(t.get_compiler(), get_prop, rhs);
                // TODO(b/144593112): Stop adding JSDoc when this pass moves to always be after
                // typechecking
                assign.set_jsdoc_info(t, EXPORT_ASSIGN_CONST_JSDOC.clone());
                let expr_result = self
                    .ast_factory
                    .expr_result(t.get_compiler(), assign)
                    .srcref_tree_if_missing(t, node_for_source_info.unwrap());
                script.add_child_to_back(t, expr_result);
            }
        }

        module_var
    }

    // port: Es6RewriteModules#addGetterExport
    fn add_getter_export(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        for_source_info: NodeId,
        obj_lit: NodeId,
        exported_name: &JsString,
        value: NodeId,
    ) {
        self.added_getter_names.push(exported_name.clone());
        let getter = self
            .ast_factory
            .create_getter_def(compiler, exported_name.clone(), value);
        getter.put_boolean_prop(compiler, NodeId::MODULE_EXPORT, true);
        obj_lit.add_child_to_back(compiler, getter);

        if !self.ast_factory.is_adding_types() {
            // TODO(b/143904518): Remove this code when this pass is permanently moved after type
            // checking
            // Type checker doesn't infer getters so mark the return as unknown.
            // { /** @return {?} */ get foo() { return foo; } }
            let mut builder = JSDocInfo::builder();
            builder.parse_documentation();
            let qmark = compiler
                .new_node(Token::QMARK)
                .srcref(compiler, for_source_info);
            builder.record_return_type(Some(Arc::new(JSTypeExpression::new(
                qmark,
                string_value_of(script.get_source_file_name(compiler).as_deref()),
            ))));
            getter.set_jsdoc_info(compiler, builder.build());
        } else {
            // For a property typed as number, synthesize a type `function(): number`.
            let value_type = value.get_jstype(compiler);
            let (registry, ast) = compiler.get_type_registry_and_ast();
            let function_type =
                registry.create_function_type(ast, check_not_null!(value_type), &[]);
            getter.set_jstype(compiler, Some(function_type));
        }

        getter.srcref_tree_if_missing(compiler, for_source_info);
        let last = getter
            .get_first_child(compiler)
            .unwrap()
            .get_last_child(compiler)
            .unwrap();
        compiler.report_change_to_enclosing_scope(last);
        compiler.report_change_to_enclosing_scope(getter);
    }

    // port: Es6RewriteModules#rewriteRequires
    fn rewrite_requires(&mut self, compiler: &mut AbstractCompiler, script: NodeId) {
        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_callback_post_order(
                |t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>| {
                    if n.is_call(t) {
                        let fn_ = n.get_first_child(t).unwrap();
                        if GOOG_REQUIRE.matches(t, fn_) || GOOG_REQUIRETYPE.matches(t, fn_) {
                            // TODO(tjgq): This will rewrite both type references and code
                            // references. For goog.requireType, the latter are potentially broken
                            // because the symbols aren't guaranteed to be available at run time.
                            // A separate pass needs to be added to detect these incorrect uses of
                            // goog.requireType.
                            self.visit_require_or_get(
                                t,
                                n,
                                parent.unwrap(),
                                /* isRequire= */ true,
                            );
                        } else if GOOG_MODULE_GET.matches(t, fn_) {
                            self.visit_goog_module_get(t, n, parent.unwrap());
                        }
                    }
                },
            )
            .traverse(script);
        // Rust-only (performance divergence): pass 2 only inlines names from
        // `names_to_inline_by_alias`; when empty, it has no effect.
        if self.names_to_inline_by_alias.is_empty() {
            return;
        }
        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_callback_post_order(
                |t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>| {
                    let info = n.get_jsdoc_info(t);
                    if let Some(info) = info {
                        for type_node in info.get_type_nodes() {
                            self.inline_aliased_types(t, type_node);
                        }
                    }

                    if n.is_name(t) && self.names_to_inline_by_alias.contains_key(&n.get_string(t))
                    {
                        let scope = t.get_scope();
                        let name = n.get_string(t);
                        let v = scope.get_var(t.get_compiler(), name.clone());
                        if v.is_none_or(|v| v.get_name_node(t.get_compiler()) != Some(n)) {
                            let replacement_name =
                                self.names_to_inline_by_alias.get(&name).unwrap().clone();
                            let replacement = replacement_name
                                .to_qname(t.get_compiler(), &self.ast_factory)
                                .srcref_tree(t, n);
                            n.replace_with(t, replacement);
                        }
                    }
                },
            )
            .traverse(script);
    }

    // port: Es6RewriteModules#inlineAliasedTypes
    fn inline_aliased_types(&self, t: &mut NodeTraversal<'_>, type_node: NodeId) {
        if type_node.is_string_lit(t) {
            let name = type_node.get_string(t);
            let split = dot_splitter_split_to_list(&name, 2);

            // We've already removed the alias.
            let scope = t.get_scope();
            if scope.get_var(t.get_compiler(), split[0].clone()).is_none() {
                let replacement = self.names_to_inline_by_alias.get(&split[0]);
                if let Some(replacement) = replacement {
                    let mut rest = JsString::from("");
                    if split.len() == 2 {
                        rest = JsString::from(".").concat(&split[1]);
                    }
                    type_node.set_original_name(t, Some(name));
                    let new_name = replacement.alias_name().join(t).concat(&rest);
                    type_node.set_string(t, new_name);
                    t.report_code_change();
                }
            }
        }
        let mut child = type_node.get_first_child(t);
        while let Some(c) = child {
            self.inline_aliased_types(t, c);
            child = c.get_next(t);
        }
    }

    // port: Es6RewriteModules#visitGoogModuleGet
    fn visit_goog_module_get(
        &mut self,
        t: &mut NodeTraversal<'_>,
        get_call: NodeId,
        parent: NodeId,
    ) {
        if !get_call.has_two_children(t) || !get_call.get_last_child(t).unwrap().is_string_lit(t) {
            t.report(get_call, &INVALID_GET_NAMESPACE, &[]);
            return;
        }

        // Module has already been turned into a script at this point.
        if t.in_global_hoist_scope() {
            t.report(get_call, &MODULE_USES_GOOG_MODULE_GET, &[]);
            return;
        }

        self.visit_require_or_get(t, get_call, parent, /* isRequire= */ false);
    }

    /// Gets some made-up metadata for the given Closure namespace.
    ///
    /// This is used when the namespace is not part of the input so that this pass can be fault
    /// tolerant and still rewrite to something. Some tools don't care about rewriting correctly
    /// and just want the type information of this module (e.g. clutz).
    // port: Es6RewriteModules#getFallbackMetadataForNamespace
    fn get_fallback_metadata_for_namespace(&self, namespace: &JsString) -> Arc<ModuleMetadata> {
        // Assume a provide'd file to be consistent with goog.module rewriting.
        let mut builder = ModuleMetadata::builder();
        builder
            .module_type(ModuleType::GOOG_PROVIDE)
            .uses_closure(true)
            .is_test_only(false);
        builder.goog_namespaces_builder().add(namespace.clone());
        builder.build()
    }

    // port: Es6RewriteModules#visitRequireOrGet
    fn visit_require_or_get(
        &mut self,
        t: &mut NodeTraversal<'_>,
        require_call: NodeId,
        parent: NodeId,
        is_require: bool,
    ) {
        if !require_call.has_two_children(t)
            || !require_call.get_last_child(t).unwrap().is_string_lit(t)
        {
            t.report(require_call, &INVALID_REQUIRE_NAMESPACE, &[]);
            return;
        }

        // Module has already been turned into a script at this point.
        if is_require && !t.get_scope().is_global(t.get_compiler()) {
            t.report(require_call, &INVALID_CLOSURE_CALL_SCOPE_ERROR, &[]);
            return;
        }

        let namespace = require_call.get_last_child(t).unwrap().get_string(t);

        let grandparent = parent.get_parent(t).unwrap();
        let is_stored_in_declaration = NodeUtil::is_declaration(t, grandparent);

        if is_stored_in_declaration && !grandparent.is_const(t) {
            let error = JSError::make(t, grandparent, &LHS_OF_GOOG_REQUIRE_MUST_BE_CONST, &[]);
            t.get_compiler().report(error);
        }

        let mut m = self
            .module_metadata_map
            .get_modules_by_goog_namespace()
            .get(&namespace)
            .cloned();

        let is_from_fallback_metadata = m.is_none();
        if is_from_fallback_metadata {
            t.report(
                require_call,
                &MISSING_MODULE_OR_PROVIDE,
                &[&namespace.to_string()],
            );
            m = Some(self.get_fallback_metadata_for_namespace(&namespace));
        }
        let m = m.unwrap();

        if is_stored_in_declaration {
            if is_require {
                let to_detach;

                if parent.is_destructuring_lhs(t) {
                    check_state!(parent.get_first_child(t).unwrap().is_object_pattern(t));
                    to_detach = grandparent;
                    let mut child = parent.get_first_first_child(t);
                    while let Some(c) = child {
                        check_state!(
                            c.is_string_key(t) && c.get_first_child(t).unwrap().is_name(t),
                            "%s",
                            c.to_string(t)
                        );
                        let rep = self
                            .get_global_name_and_type(
                                t.get_compiler(),
                                &m,
                                Some(&namespace),
                                is_from_fallback_metadata,
                            )
                            .getprop(&c.get_string(t));
                        let alias = c.get_first_child(t).unwrap().get_string(t);
                        self.names_to_inline_by_alias.insert(alias, rep);
                        child = c.get_next(t);
                    }
                } else if parent.is_name(t) {
                    let alias = self.get_global_name_and_type(
                        t.get_compiler(),
                        &m,
                        Some(&namespace),
                        is_from_fallback_metadata,
                    );
                    self.names_to_inline_by_alias
                        .insert(parent.get_string(t), alias);

                    to_detach = grandparent;
                } else {
                    check_state!(parent.is_expr_result(t));
                    to_detach = parent;
                }
                to_detach.detach(t);
            } else {
                let name = self.get_global_name_and_type(
                    t.get_compiler(),
                    &m,
                    Some(&namespace),
                    is_from_fallback_metadata,
                );
                let replacement = name
                    .to_qname(t.get_compiler(), &self.ast_factory)
                    .srcref_tree(t, require_call);
                require_call.replace_with(t, replacement);
            }
        } else {
            check_state!(require_call.get_parent(t).unwrap().is_expr_result(t));
            require_call.get_parent(t).unwrap().detach(t);
        }
    }

    /// Looks up information about the globalized name and type of a given module
    ///
    /// `metadata` is required: the metadata for the module or provide being imported;
    /// `goog_namespace` is optional; `is_from_missing_module_or_provide` is whether the metadata
    /// is synthesized fallback metadata.
    // port: Es6RewriteModules#getGlobalNameAndType
    fn get_global_name_and_type(
        &self,
        compiler: &mut AbstractCompiler,
        metadata: &ModuleMetadata,
        goog_namespace: Option<&JsString>,
        is_from_missing_module_or_provide: bool,
    ) -> GlobalizedModuleName {
        if is_from_missing_module_or_provide {
            // The missing namespace presumably does not have a corresponding type defined in the
            // scope. Use the unknownType instead of asking ModuleRenaming to look up the type.
            let global_name = ModuleRenaming::get_global_name(compiler, metadata, goog_namespace);
            return GlobalizedModuleName::create_from_name(global_name, self.unknown_type);
        }
        let scope = match self.global_typed_scope {
            Some(scope) => GlobalTypedScope::Some(compiler, scope),
            None => GlobalTypedScope::None(compiler),
        };
        GlobalizedModuleName::create(scope, metadata, goog_namespace)
    }

    /// Add alias nodes to the symbol table as they going to be removed by rewriter. Example
    /// aliases:
    ///
    /// ```text
    ///   import * as foo from './foo';
    ///   import {doBar} from './bar';
    ///
    ///   console.log(doBar);
    /// ```
    ///
    /// `n` is the alias node. In the example above alias nodes are foo, doBar, and doBar.
    /// `module` is the name of the module currently being processed.
    // port: Es6RewriteModules#maybeAddAliasToSymbolTable
    fn maybe_add_alias_to_symbol_table(&self, ast: &mut Ast, n: NodeId, module: Option<&str>) {
        let Some(preprocessor_symbol_table) = &self.preprocessor_symbol_table else {
            return;
        };
        let mut preprocessor_symbol_table = preprocessor_symbol_table.lock().unwrap();
        n.put_boolean_prop(ast, NodeId::MODULE_ALIAS, true);
        // Alias can be used in js types. Types have node type STRING and not NAME so we have to
        // use their name as string.
        let node_name = if n.is_string_lit(ast) || n.is_import_star(ast) {
            Some(n.get_string(ast))
        } else {
            preprocessor_symbol_table.get_qualified_name(ast, n)
        };
        // We need to include module as part of the name because aliases are local to current
        // module. Aliases with the same name from different module should be completely different
        // entities.
        let name = JsString::from(format!("alias_{}_", string_value_of(module)))
            .concat(&node_name.unwrap_or_else(|| JsString::from("null")));
        preprocessor_symbol_table.add_reference_with_name(n, Some(name));
    }

    /// Add reference to a file that current module imports. Example:
    ///
    /// ```text
    /// import * as qux from '../some/file.js';
    /// ```
    ///
    /// Will add a reference to file.js on the string node `'../some/file.js'`.
    ///
    /// `import_string_node` is the string node from the import statement that references imported
    /// file. In the example above it is the '../some/file.js' STRING node. `imported_file_path` is
    /// the absolute path to the imported file. In the example above it can be
    /// myproject/folder/some/file.js
    // port: Es6RewriteModules#maybeAddImportedFileReferenceToSymbolTable
    fn maybe_add_imported_file_reference_to_symbol_table(
        &self,
        compiler: &mut AbstractCompiler,
        import_string_node: NodeId,
        imported_file_path: &str,
    ) {
        let Some(preprocessor_symbol_table) = &self.preprocessor_symbol_table else {
            return;
        };
        let mut preprocessor_symbol_table = preprocessor_symbol_table.lock().unwrap();

        // If this if the first import that mentions importedFilePath then we need to create a
        // SCRIPT node for the imported file.
        if preprocessor_symbol_table
            .get_symbol_slot(&JsString::from(imported_file_path))
            .is_none()
        {
            let script_node = compiler.get_script_node(imported_file_path);
            if let Some(script_node) = script_node {
                preprocessor_symbol_table
                    .add_reference_with_name(script_node, Some(JsString::from(imported_file_path)));
            }
        }

        preprocessor_symbol_table
            .add_reference_with_name(import_string_node, Some(JsString::from(imported_file_path)));
    }

    // port: Es6RewriteModules#declareGlobalVariable
    fn declare_global_variable(&self, n: NodeId, t: &mut NodeTraversal<'_>) {
        let current_script = t.get_current_script();
        let input = t.get_input().cloned();
        self.declare_global_variable_direct(t.get_compiler(), n, current_script, input);
    }

    fn declare_global_variable_direct(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        current_script: Option<NodeId>,
        input: Option<crate::compiler_input::CompilerInput>,
    ) {
        check_state!(n.is_name(compiler));
        if !self.ast_factory.is_adding_types() {
            return;
        }
        let global_typed_scope = check_not_null!(self.global_typed_scope);

        let name = n.get_string(compiler);
        if global_typed_scope.has_own_slot(compiler, name.clone()) {
            let current_script = current_script.unwrap();
            compiler.report(JSError::make(
                compiler,
                current_script,
                &ILLEGAL_MODULE_RENAMING_CONFLICT,
                &[&name.to_string()],
            ));
        } else {
            let type_ = check_not_null!(n.get_jstype(compiler));
            global_typed_scope.declare(compiler, name, Some(n), Some(type_), input, false);
        }
    }
}

impl CompilerPass for Es6RewriteModules {
    // port: Es6RewriteModules#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_argument!(externs.is_root(compiler), "%s", externs.to_string(compiler));
        check_argument!(root.is_root(compiler), "%s", root.to_string(compiler));
        self.has_es6_goog_namespace = self
            .module_metadata_map
            .get_modules_by_goog_namespace()
            .values()
            .any(|m| m.is_es6_module());
        self.top_level_only = if compiler.has_seen_name(WatchedName::Goog)
            || compiler.has_seen_token(Token::IMPORT_META)
        {
            TopLevelMode::Off
        } else {
            *TOP_LEVEL_MODE
        };
        NodeTraversal::traverse_roots(compiler, self, externs, root);
        // It is unusual to call this NodeUtil method instead of the TranspilationPasses one. This
        // pass is included in the {@code dependency_resolution} BUILD target and does not have
        // access to {@code TranspilationPasses}. Adding that dep produces a cycle in the BUILD dep
        // graph. Regular transpiler passes must use the {@code
        // TranspilationPasses.maybeMarkFeaturesAsTranspiledAway}
        NodeUtil::remove_feature_from_all_scripts(compiler, root, Feature::MODULES);
        // This pass may add getters properties on module objects.
        let skip_mode = *SKIP_GETTERS_MODE;
        let can_skip_getters = skip_mode != SkipGettersMode::Off
            && !self.renamed_object
            && compiler.get_accessor_summary().is_some()
            && compiler
                .get_options()
                .get_assume_properties_are_statically_analyzable()
            && !compiler.get_options().get_process_common_js_modules()
            && !compiler.get_options().get_angular_pass()
            && (self.added_getter_names.is_empty()
                || compiler.get_options().get_typed_ast_output_file().is_none());
        if can_skip_getters {
            let mut updated_summary: Option<Arc<crate::accessor_summary::AccessorSummary>> = None;
            if !self.added_getter_names.is_empty() {
                let existing = compiler.get_accessor_summary().unwrap();
                let needs_update = self.added_getter_names.iter().any(|name| {
                    !existing
                        .get_accessors()
                        .get(name)
                        .is_some_and(|k| k.has_getter())
                });
                if needs_update {
                    let mut accessors = existing.get_accessors().clone();
                    for name in &self.added_getter_names {
                        accessors
                            .entry(name.clone())
                            .and_modify(|k| {
                                *k = k.union_with(
                                    crate::accessor_summary::PropertyAccessKind::GETTER_ONLY,
                                );
                            })
                            .or_insert(crate::accessor_summary::PropertyAccessKind::GETTER_ONLY);
                    }
                    updated_summary = Some(Arc::new(
                        crate::accessor_summary::AccessorSummary::create(accessors),
                    ));
                }
            }
            if skip_mode == SkipGettersMode::Verify {
                let expected = updated_summary
                    .unwrap_or_else(|| Arc::clone(compiler.get_accessor_summary().unwrap()));
                GatherGetterAndSetterProperties::update(compiler, externs, root);
                let actual = compiler.get_accessor_summary().unwrap();
                assert_eq!(
                    expected.get_accessors().len(),
                    actual.get_accessors().len(),
                    "CLOSURE_RS_ES6_SKIP_GETTERS=verify: accessor count mismatch"
                );
                for (k, v) in expected.get_accessors() {
                    assert_eq!(
                        actual.get_accessors().get(k),
                        Some(v),
                        "CLOSURE_RS_ES6_SKIP_GETTERS=verify: accessor mismatch for {k}"
                    );
                }
            } else if let Some(summary) = updated_summary {
                compiler.set_accessor_summary(summary);
            }
        } else {
            GatherGetterAndSetterProperties::update(compiler, externs, root);
        }
    }
}

impl Callback for Es6RewriteModules {
    /// Rust-only (performance divergence): without a NAME `goog` in the arena (a
    /// goog.declareModuleId call needs one) or an `import.meta`, `visit` acts only on scripts and
    /// on imports and exports, which sit at the top level of a module body; the subtree of an
    /// import or export is visited before it and its other nodes do nothing. So a module script
    /// is walked only there, in the traversal's order (the next sibling read before a member is
    /// visited), with the traversal at the script (its change scope, current script and input).
    /// Java traverses every module.
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if !self.should_traverse(t, script, parent) {
            return false;
        }
        if self.top_level_only != TopLevelMode::On {
            return true;
        }
        let mut child = script.get_first_child(t);
        while let Some(c) = child {
            let next = c.get_next(t);
            if c.is_module_body(t) {
                let mut statement = c.get_first_child(t);
                while let Some(s) = statement {
                    let next = s.get_next(t);
                    if s.is_import(t) || s.is_export(t) {
                        self.visit(t, s, Some(c));
                    }
                    statement = next;
                }
            }
            child = next;
        }
        self.visit(t, script, parent);
        false
    }

    // port: Es6RewriteModules#shouldTraverse
    fn should_traverse(
        &mut self,
        node_traversal: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        if n.is_script(node_traversal) {
            // Rust-only (performance divergence): the outer traversal never reads its syntactic
            // scope (RenameGlobalVars and rewrite_requires each run their own traversal), and
            // RewriteRequiresForEs6Modules can only match when an ES6 module declared a Closure
            // namespace.
            if self.has_es6_goog_namespace {
                RewriteRequiresForEs6Modules {
                    outer: self,
                    rename_table: RenameTable::default(),
                }
                .rewrite(node_traversal.get_compiler(), n);
            }
            if Self::is_es6_module_root(node_traversal, n) {
                self.clear_per_file_state();
            } else {
                return false;
            }
        }
        true
    }

    // port: Es6RewriteModules#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if self.top_level_only == TopLevelMode::Verify && (n.is_import(t) || n.is_export(t)) {
            let parent = parent.unwrap();
            assert!(
                parent.is_module_body(t) && parent.get_parent(t).is_some_and(|p| p.is_script(t)),
                "CLOSURE_RS_ES6_MODULES_TOP_LEVEL=verify: {} is not at the top level of a module \
                 body (parent {})",
                n.to_string(t),
                parent.to_string(t)
            );
        }
        if n.is_import(t) {
            self.maybe_warn_extern_module(t, n, parent.unwrap());
            self.visit_import(t, n, parent.unwrap());
        } else if n.is_export(t) {
            self.maybe_warn_extern_module(t, n, parent.unwrap());
            self.visit_export(t, n, parent.unwrap());
        } else if n.is_script(t) {
            self.visit_script(t, n);
        } else if n.is_call(t) {
            if GOOG_DECLAREMODULEID.matches(t, n.get_first_child(t).unwrap()) {
                n.get_parent(t).unwrap().detach(t);
            }
        } else if n.is_import_meta(t) {
            #[allow(clippy::collapsible_if)]
            if self.chunk_output_type != ChunkOutputType::ES_MODULES {
                // Since import.meta cannot be transpiled, we are only supporting it when the
                // output format is a module. The default output format type is just script.
                t.report(
                    n,
                    &transpilation_util::CANNOT_CONVERT,
                    &["import.meta. Use --chunk_output_type=ES_MODULES to allow passthrough support."],
                );
            }
        }
    }
}

/// Checks for goog.require, goog.requireType, goog.module.get and goog.forwardDeclare calls that
/// are meant to import ES6 modules and rewrites them.
// port: Es6RewriteModules.RewriteRequiresForEs6Modules
struct RewriteRequiresForEs6Modules<'a> {
    outer: &'a Es6RewriteModules,
    // An (s, old, new) entry indicates that occurrences of `old` in scope `s` should be rewritten
    // as `new`. This is used to rewrite namespaces that appear in calls to goog.requireType and
    // goog.forwardDeclare.
    rename_table: RenameTable,
}

impl RewriteRequiresForEs6Modules<'_> {
    // port: Es6RewriteModules.RewriteRequiresForEs6Modules#rewrite
    fn rewrite(&mut self, compiler: &mut AbstractCompiler, script_node: NodeId) {
        self.rename_table = RenameTable::default();
        NodeTraversal::traverse(compiler, script_node, self);

        if !self.rename_table.is_empty() {
            NodeTraversal::traverse(
                compiler,
                script_node,
                &mut Es6RenameTypeReferences::new(&self.rename_table),
            );
        }
    }
}

impl Callback for RewriteRequiresForEs6Modules<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let Some((facts, first)) = t.bundled_script_prefix(script, SnapshotUse::Syntax) else {
            return true;
        };
        if facts.may_have_calls {
            return true;
        }
        t.traverse_script_suffix(script, parent, first, self);
        false
    }

    // port: Es6RewriteModules.RewriteRequiresForEs6Modules#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if !n.is_call(t) {
            return;
        }

        let call_target = n.get_first_child(t).unwrap();
        if !call_target.is_get_prop(t) {
            return;
        }

        let is_require = GOOG_REQUIRE.matches(t, call_target);
        let is_require_type = GOOG_REQUIRETYPE.matches(t, call_target);
        let is_get = GOOG_MODULE_GET.matches(t, call_target);
        let is_forward_declare = GOOG_FORWARDDECLARE.matches(t, call_target);

        if !is_require && !is_require_type && !is_get && !is_forward_declare {
            return;
        }

        if !n.has_two_children(t) || !n.get_last_child(t).unwrap().is_string_lit(t) {
            // Reported in CheckClosureImports, don't report here.

            return;
        }

        let outer = self.outer;
        let name = n.get_last_child(t).unwrap().get_string(t);
        let module_metadata = outer
            .module_metadata_map
            .get_modules_by_goog_namespace()
            .get(&name)
            .cloned();

        let Some(module_metadata) = module_metadata.filter(|m| m.is_es6_module()) else {
            return;
        };

        // TODO(johnplaisted): Once we have an alternative to forwardDeclare / requireType that
        // doesn't require Closure Library warn about those too.
        // TODO(johnplaisted): Once we have import() support warn about goog.module.get.
        if is_require {
            let input = t.get_input().unwrap().clone();
            let path = input.get_path(t.get_compiler()).to_string();
            let current_module_metadata =
                outer.module_metadata_map.get_modules_by_path().get(&path);
            if current_module_metadata.is_some_and(|m| m.is_es6_module()) {
                t.report(n, &SHOULD_IMPORT_ES6_MODULE, &[]);
            }
        }

        if is_get && t.in_global_hoist_scope() {
            return;
        }

        let statement_node = NodeUtil::get_enclosing_statement(t, n).unwrap();
        let import_has_alias = NodeUtil::is_name_declaration(t, Some(statement_node));
        if import_has_alias {
            if statement_node
                .get_first_child(t)
                .unwrap()
                .is_destructuring_lhs(t)
            {
                if is_forward_declare {
                    // const {a, c:b} = goog.forwardDeclare('an.es6.namespace');
                    t.report(n, &INVALID_DESTRUCTURING_FORWARD_DECLARE, &[]);
                    return;
                }
                if is_require_type {
                    if !statement_node.is_const(t) {
                        t.report(statement_node, &REQUIRE_TYPE_FOR_ES6_SHOULD_BE_CONST, &[]);
                        return;
                    }
                    // const {a, c:b} = goog.requireType('an.es6.namespace');
                    let mut child = statement_node
                        .get_first_first_child(t)
                        .unwrap()
                        .get_first_child(t);
                    while let Some(c) = child {
                        check_state!(c.is_string_key(t));
                        check_state!(c.get_first_child(t).unwrap().is_name(t));
                        let scope_root = t.get_scope_root().unwrap();
                        let key = c.get_first_child(t).unwrap().get_string(t);
                        let value =
                            ModuleRenaming::get_global_name(t, &module_metadata, Some(&name))
                                .getprop(c.get_string(t))
                                .join(t);
                        self.rename_table.insert((scope_root, key), value);
                        child = c.get_next(t);
                    }
                } else {
                    // Work around a bug in the type checker where destructuring can create
                    // too many layers of aliases and confuse the type checker. b/112061124.

                    // const {a, c:b} = goog.require('an.es6.namespace');
                    // const a = module$es6.a;
                    // const b = module$es6.c;
                    let obj_pattern = statement_node.get_first_first_child(t).unwrap();
                    if obj_pattern.has_children(t) {
                        let current_script = t.get_current_script().unwrap();
                        NodeUtil::add_feature_to_script(
                            t.get_compiler(),
                            current_script,
                            Feature::CONST_DECLARATIONS,
                        );
                    }
                    let mut child = obj_pattern.get_first_child(t);
                    while let Some(c) = child {
                        check_state!(c.is_string_key(t));
                        check_state!(c.get_first_child(t).unwrap().is_name(t));
                        let global_name = outer
                            .get_global_name_and_type(
                                t.get_compiler(),
                                &module_metadata,
                                Some(&name),
                                /* isFromMissingModuleOrProvide= */ false,
                            )
                            .getprop(&c.get_string(t));
                        let qname = global_name.to_qname(t.get_compiler(), &outer.ast_factory);
                        let const_name = c.get_first_child(t).unwrap().get_string(t);
                        let const_node = outer.ast_factory.create_single_const_name_declaration(
                            t.get_compiler(),
                            const_name,
                            qname,
                        );
                        const_node.srcref_tree(t, c);
                        const_node.insert_before(t, statement_node);
                        child = c.get_next(t);
                    }
                }
                statement_node.detach(t);
                t.report_code_change();
            } else if is_forward_declare || is_require_type {
                if !statement_node.is_const(t) {
                    let diagnostic = if is_forward_declare {
                        &FORWARD_DECLARE_FOR_ES6_SHOULD_BE_CONST
                    } else {
                        &REQUIRE_TYPE_FOR_ES6_SHOULD_BE_CONST
                    };
                    t.report(statement_node, diagnostic, &[]);
                    return;
                }
                // const namespace = goog.forwardDeclare('an.es6.namespace');
                // const namespace = goog.requireType('an.es6.namespace');
                let scope_root = t.get_scope_root().unwrap();
                let key = statement_node.get_first_child(t).unwrap().get_string(t);
                let value =
                    ModuleRenaming::get_global_name(t, &module_metadata, Some(&name)).join(t);
                self.rename_table.insert((scope_root, key), value);
                statement_node.detach(t);
                t.report_code_change();
            } else {
                // const module = goog.require('an.es6.namespace');
                // const module = module$es6;
                let root =
                    ModuleRenaming::get_global_name(t, &module_metadata, Some(&name)).get_root(t);
                let replacement = outer
                    .ast_factory
                    .create_name(t.get_compiler(), root, AstFactory::type_node(n))
                    .srcref_tree(t, n);
                n.replace_with(t, replacement);
                t.report_code_change();
            }
        } else {
            if is_forward_declare || is_require_type {
                // goog.forwardDeclare('an.es6.namespace')
                // goog.requireType('an.es6.namespace')
                let scope_root = t.get_scope_root().unwrap();
                let value =
                    ModuleRenaming::get_global_name(t, &module_metadata, Some(&name)).join(t);
                self.rename_table.insert((scope_root, name.clone()), value);
                statement_node.detach(t);
            } else {
                // goog.require('an.es6.namespace')
                if statement_node.is_expr_result(t) && statement_node.get_first_child(t) == Some(n)
                {
                    statement_node.detach(t);
                } else {
                    let root = ModuleRenaming::get_global_name(t, &module_metadata, Some(&name))
                        .get_root(t);
                    let replacement = outer
                        .ast_factory
                        .create_name(t.get_compiler(), root, AstFactory::type_node(n))
                        .srcref_tree(t, n);
                    n.replace_with(t, replacement);
                }
            }
            t.report_code_change();
        }
    }
}

/// Traverses a node tree and
///
/// 1. Appends a suffix to all global variable names defined in this module.
/// 2. Changes references to imported values to access the exported variable.
// port: Es6RewriteModules.RenameGlobalVars
struct RenameGlobalVars<'a> {
    outer: &'a Es6RewriteModules,
    this_module: Arc<Module>,
    /// Rust-only (performance divergence): root SCRIPT node of this traversal; used to capture the
    /// script's top-level declared names once without materializing inner function/block scopes.
    script: NodeId,
    /// Rust-only (performance divergence): Bloom mask over `(script top-level vars ∪
    /// this_module.bound_names())` so unrelated NAMEs skip `t.get_scope()`.
    candidate_mask: u64,
    candidate_names: LookupSet<JsString>,
    /// Rust-only (performance divergence): caches `name -> name$$module$...` per module so
    /// repeated references to the same top-level variable allocate once instead of per reference.
    renamed_locals: closure_rhino::fast_hash::LookupMap<JsString, JsString>,
    /// Rust-only (performance divergence): tracks whether any `goog` NAME may exist after renaming
    /// so `rewrite_requires` can skip pure ES6 modules in O(1).
    saw_goog: bool,
    /// Rust-only (performance divergence): `$$` and the global name of this module, which ends
    /// the global name of each module-level variable. Java derives the module's name from its path
    /// again at every reference (`ModuleRenaming#getGlobalName`), and splits the variable's
    /// global name into the terms of a qualified name only to join them again.
    global_name_suffix: Option<JsString>,
}

impl<'a> RenameGlobalVars<'a> {
    fn new(outer: &'a Es6RewriteModules, this_module: Arc<Module>, script: NodeId) -> Self {
        Self {
            outer,
            this_module,
            script,
            candidate_mask: 0,
            candidate_names: LookupSet::default(),
            renamed_locals: closure_rhino::fast_hash::LookupMap::default(),
            saw_goog: false,
            global_name_suffix: None,
        }
    }

    #[inline]
    fn name_bit(name: &JsString) -> u64 {
        1u64 << (name.hash_code() as u32 & 63)
    }

    #[inline]
    fn is_candidate(&self, name: &JsString) -> bool {
        (self.candidate_mask & Self::name_bit(name)) != 0 && self.candidate_names.contains(name)
    }

    fn init_candidates(&mut self, t: &mut NodeTraversal<'_>) {
        use crate::abstract_scope::AbstractScope;
        let root_scope = t.get_scope();
        let compiler = t.get_compiler();
        let data = root_scope.scope_data(compiler);
        let bound_names = self.this_module.bound_names();
        self.candidate_names
            .reserve(data.vars.len() + bound_names.len());
        let mut mask = 0u64;
        for (name, _) in data.vars.iter() {
            mask |= Self::name_bit(name);
            self.candidate_names.insert(name.clone());
        }
        for name in bound_names.keys() {
            mask |= Self::name_bit(name);
            self.candidate_names.insert(name.clone());
        }
        self.candidate_mask = mask;
    }
    /// Replaces the reference to a given binding. See
    /// `ModuleRenaming#getGlobalNameForJsDoc(ModuleMap, Binding, List)` for a JS Doc version.
    ///
    /// For example:
    ///
    /// ```text
    ///   // bar
    ///   export let baz = {qux: 0};
    /// ```
    ///
    /// ```text
    ///   // foo
    ///   import * as bar from 'bar';
    ///   export {bar};
    /// ```
    ///
    /// ```text
    ///   import * as foo from 'foo';
    ///   use(foo.bar.baz.qux);
    /// ```
    ///
    /// Should call this method with the binding and node for `foo`. In this example any of these
    /// properties could also be modules. This method will replace as much as the GETPROP as it
    /// can with module exported variables. Meaning in the above example this would return
    /// something like "baz$$module$bar.qux", whereas if this method were called for just
    /// "foo.bar" it would return "module$bar", as it refers to a module object itself.
    ///
    /// `n` is the node to replace; `binding` the binding nameNode is a reference to.
    // port: Es6RewriteModules.RenameGlobalVars#replace
    fn replace(&self, compiler: &mut AbstractCompiler, mut n: NodeId, binding: &Binding) -> NodeId {
        check_state!(n.is_name(compiler));
        let outer = self.outer;
        let mut binding = binding.clone();

        while binding.is_module_namespace()
            && binding.metadata().is_es6_module()
            && n.get_parent(compiler).unwrap().is_get_prop(compiler)
        {
            let property_name = n.get_parent(compiler).unwrap().get_string(compiler);
            let m = outer
                .get_module(
                    binding
                        .metadata()
                        .path()
                        .expect("java.lang.NullPointerException"),
                )
                .expect("java.lang.NullPointerException");
            if let Some(b) = m.namespace().get(&property_name) {
                binding = b.clone();
                n = n.get_parent(compiler).unwrap();
            } else {
                // This means someone referenced an invalid export on a module object. This
                // should be an error, so just rewrite and let the type checker complain later.
                // It isn't a super clear error, but we're working on type checking modules soon.
                break;
            }
        }

        let global_name = ModuleRenaming::get_global_name_of_binding(compiler, &binding);
        let new_node;
        if !global_name.is_simple(compiler) {
            let root = global_name.get_root(compiler);
            let joined = global_name.join(compiler).to_string_lossy();
            new_node =
                // we might encounter a name not in the global scope when requiring a missing
                // symbol.
                if outer
                    .global_typed_scope
                    .is_some_and(|scope| scope.has_slot(compiler, root.clone()))
                {
                    outer.ast_factory.create_qname_using_js_type_info(
                        compiler,
                        outer.global_typed_scope,
                        &joined,
                    )
                } else {
                    outer
                        .ast_factory
                        .create_qname_with_unknown_type(compiler, &joined)
                };
        } else {
            // Because this pass does not update the global scope with injected names,
            // t.getScope() will not contain a declaration for this global name. Fortunately, we
            // already have the JSType on the existing node to pass to AstFactory.
            let root = global_name.get_root(compiler);
            new_node = outer
                .ast_factory
                .create_name(compiler, root, AstFactory::type_node(n));
        }

        // For kythe: the new node only represents the last name it replaced, not all the names.
        // e.g. if we rewrite `a.b.c.d.e` to `x.d.e`, then `x` should map to `c`, not `a.b.c`.
        n.replace_with(compiler, new_node);
        new_node.srcref_tree(compiler, n);
        let original_name = n.get_string(compiler);
        new_node.set_original_name(compiler, Some(original_name));
        new_node
    }

    /// Replace type name references. Change short names to fully qualified names with namespace
    /// prefixes. Eg: {Foo} becomes {module$test.Foo}.
    // port: Es6RewriteModules.RenameGlobalVars#fixTypeNode
    fn fix_type_node(&self, t: &mut NodeTraversal<'_>, type_node: NodeId) {
        let outer = self.outer;
        if type_node.is_string_lit(t) {
            // Rust-only (performance divergence): reuse `self.this_module` (same script) and skip
            // `t.get_scope()` when the base name is neither a top-level var nor a module binding.
            let this_module = &self.this_module;
            let name = type_node.get_string(t);
            let dot = name.index_of_char(b'.' as u16);
            let candidate = if dot < 0 {
                self.is_candidate(&name)
            } else {
                self.is_candidate(&name.substring(0, dot as usize))
            };
            if candidate {
                let splitted = dot_splitter_split_to_list(&name, 0);
                let base_name = splitted[0].clone();
                let mut rest = JsString::from("");
                if splitted.len() > 1 {
                    rest = name.substring_from(base_name.length());
                }
                let scope = t.get_scope();
                let var = scope.get_var(t.get_compiler(), base_name.clone());
                if var.is_some_and(|var| var.is_global(t.get_compiler())) {
                    let new_name = ModuleRenaming::get_global_name_of_es_module_local_variable(
                        t,
                        this_module.metadata(),
                        &base_name,
                    )
                    .join(t)
                    .concat(&rest);
                    self.maybe_set_new_name(t, type_node, &name, &new_name);
                } else if var.is_none() && this_module.bound_names().contains_key(&base_name) {
                    // Imports have been detached, so they won't show up in scope. Thus if we have a
                    // variable not in scope that shares the name of an import it is the import.
                    let binding = this_module.bound_names().get(&base_name).unwrap();
                    let global_name = ModuleRenaming::get_global_name_for_js_doc(
                        t,
                        outer
                            .module_map
                            .as_ref()
                            .expect("java.lang.NullPointerException"),
                        binding,
                        &splitted[1..],
                    );
                    self.maybe_set_new_name(t, type_node, &name, &global_name);

                    if outer.preprocessor_symbol_table.is_some() {
                        // Jsdoc type node is a single STRING node that spans the whole type. For
                        // example STRING node "bar.Foo". ES6 import rewrite replaces only "module"
                        // part of the type: "bar.Foo" => "module$full$path$bar$Foo". We have to
                        // record "bar" as alias.
                        let only_base_name = t.new_string(base_name.clone()).srcref(t, type_node);
                        only_base_name.set_length(t, base_name.length() as i32);
                        let source_name = t.get_source_name();
                        outer.maybe_add_alias_to_symbol_table(
                            t,
                            only_base_name,
                            source_name.as_deref(),
                        );
                    }
                }
            }

            type_node.set_original_name(t, Some(name));
        }

        let mut child = type_node.get_first_child(t);
        while let Some(c) = child {
            self.fix_type_node(t, c);
            child = c.get_next(t);
        }
    }

    /// Rust-only (performance divergence): direct scope-tracking `&mut AbstractCompiler` walk of
    /// `script` equivalent to `NodeTraversal::traverse(compiler, script, &mut Focused::new(self))`,
    /// avoiding `Focused` pre-scan, `PathMarks`, `NodeTraversal`, and `SyntacticScope`/`VarId`
    /// arena allocations on every ES6 module.
    fn walk_script_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        input: Option<crate::compiler_input::CompilerInput>,
    ) {
        let mut top_level_vars: LookupSet<JsString> = LookupSet::default();
        let mut mask = 0u64;
        Self::collect_hoist_scope_vars(&compiler.ast, script, true, &mut |name| {
            mask |= Self::name_bit(&name);
            self.candidate_names.insert(name.clone());
            top_level_vars.insert(name);
        });

        let bound_names = self.this_module.bound_names();
        self.candidate_names.reserve(bound_names.len());
        for name in bound_names.keys() {
            mask |= Self::name_bit(name);
            self.candidate_names.insert(name.clone());
        }
        self.candidate_mask = mask;

        let mut shadowed = ShadowStack::default();
        self.walk_children_direct(
            compiler,
            script,
            script,
            &input,
            &top_level_vars,
            &mut shadowed,
        );
        self.visit_direct(
            compiler,
            script,
            script.get_parent(compiler),
            script,
            &input,
            &top_level_vars,
            &shadowed,
        );
    }

    fn collect_lhs_names(ast: &Ast, n: NodeId, out: &mut impl FnMut(JsString)) {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            out(first.get_string(ast));
        } else {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                out(lhs.get_string(ast));
            });
        }
    }

    /// Collects variables declared in a hoist scope (`SCRIPT`, function body `BLOCK`, or class
    /// static `BLOCK`), mirroring `SyntacticScopeCreator::scan_vars`.
    fn collect_hoist_scope_vars(
        ast: &Ast,
        root: NodeId,
        in_block_scope: bool,
        out: &mut impl FnMut(JsString),
    ) {
        fn scan(ast: &Ast, n: NodeId, in_block_scope: bool, out: &mut impl FnMut(JsString)) {
            match n.get_token(ast) {
                Token::VAR => {
                    RenameGlobalVars::collect_lhs_names(ast, n, out);
                    return;
                }
                Token::LET | Token::CONST => {
                    if in_block_scope {
                        RenameGlobalVars::collect_lhs_names(ast, n, out);
                    }
                    return;
                }
                Token::IMPORT => {
                    RenameGlobalVars::collect_lhs_names(ast, n, out);
                    return;
                }
                Token::EXPORT => {
                    if let Some(decl) = n.get_first_child(ast) {
                        scan(ast, decl, in_block_scope, out);
                    }
                    return;
                }
                Token::FUNCTION => {
                    if in_block_scope
                        && !NodeUtil::is_function_expression(ast, n)
                        && let Some(fn_name) = n.get_first_child(ast)
                        && fn_name.is_name(ast)
                        && !fn_name.get_string_ref(ast).is_empty()
                    {
                        out(fn_name.get_string(ast));
                    }
                    return;
                }
                Token::CLASS => {
                    if in_block_scope
                        && !NodeUtil::is_class_expression(ast, n)
                        && let Some(class_name) = n.get_first_child(ast)
                        && class_name.is_name(ast)
                        && !class_name.get_string_ref(ast).is_empty()
                    {
                        out(class_name.get_string(ast));
                    }
                    return;
                }
                Token::CATCH => {
                    if in_block_scope {
                        RenameGlobalVars::collect_lhs_names(ast, n, out);
                    }
                    if let Some(block) = n.get_second_child(ast) {
                        scan(ast, block, in_block_scope, out);
                    }
                    return;
                }
                Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY => {
                    let entering_new_block = NodeUtil::creates_block_scope(ast, n);
                    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
                        let child_block = if entering_new_block {
                            false
                        } else {
                            in_block_scope
                        };
                        let mut c = n.get_first_child(ast);
                        while let Some(cur) = c {
                            scan(ast, cur, child_block, out);
                            c = cur.get_next(ast);
                        }
                    }
                    return;
                }
                Token::DO
                | Token::WHILE
                | Token::WITH
                | Token::IF
                | Token::LABEL
                | Token::TRY
                | Token::SWITCH
                | Token::CASE
                | Token::DEFAULT_CASE => {}
                _ => return,
            }
            let mut c = n.get_first_child(ast);
            while let Some(cur) = c {
                scan(ast, cur, in_block_scope, out);
                c = cur.get_next(ast);
            }
        }

        let mut c = root.get_first_child(ast);
        while let Some(cur) = c {
            scan(ast, cur, in_block_scope, out);
            c = cur.get_next(ast);
        }
    }

    fn push_shadow_if_candidate(&self, name: JsString, shadowed: &mut ShadowStack) {
        let bit = Self::name_bit(&name);
        if (self.candidate_mask & bit) != 0 && self.candidate_names.contains(&name) {
            shadowed.push(name, bit);
        }
    }

    fn push_lhs_shadows(&self, ast: &Ast, n: NodeId, shadowed: &mut ShadowStack) {
        Self::collect_lhs_names(ast, n, &mut |s| {
            self.push_shadow_if_candidate(s, shadowed);
        });
    }

    /// Pushes candidate-matching declarations of a hoist scope (`FUNCTION` body or class static
    /// `BLOCK`) onto `shadowed`.
    fn push_hoist_shadows(&self, ast: &Ast, root: NodeId, shadowed: &mut ShadowStack) {
        if self.candidate_mask == 0 {
            return;
        }
        fn scan(
            this: &RenameGlobalVars<'_>,
            ast: &Ast,
            n: NodeId,
            in_block_scope: bool,
            shadowed: &mut ShadowStack,
        ) {
            match n.get_token(ast) {
                Token::VAR => {
                    this.push_lhs_shadows(ast, n, shadowed);
                    return;
                }
                Token::LET | Token::CONST => {
                    if in_block_scope {
                        this.push_lhs_shadows(ast, n, shadowed);
                    }
                    return;
                }
                Token::FUNCTION => {
                    if in_block_scope
                        && !NodeUtil::is_function_expression(ast, n)
                        && let Some(fn_name) = n.get_first_child(ast)
                        && fn_name.is_name(ast)
                        && !fn_name.get_string_ref(ast).is_empty()
                    {
                        this.push_shadow_if_candidate(fn_name.get_string(ast), shadowed);
                    }
                    return;
                }
                Token::CLASS => {
                    if in_block_scope
                        && !NodeUtil::is_class_expression(ast, n)
                        && let Some(class_name) = n.get_first_child(ast)
                        && class_name.is_name(ast)
                        && !class_name.get_string_ref(ast).is_empty()
                    {
                        this.push_shadow_if_candidate(class_name.get_string(ast), shadowed);
                    }
                    return;
                }
                Token::CATCH => {
                    if in_block_scope {
                        this.push_lhs_shadows(ast, n, shadowed);
                    }
                    if let Some(block) = n.get_second_child(ast) {
                        scan(this, ast, block, in_block_scope, shadowed);
                    }
                    return;
                }
                Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY => {
                    let entering_new_block = NodeUtil::creates_block_scope(ast, n);
                    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
                        let child_block = if entering_new_block {
                            false
                        } else {
                            in_block_scope
                        };
                        let mut c = n.get_first_child(ast);
                        while let Some(cur) = c {
                            scan(this, ast, cur, child_block, shadowed);
                            c = cur.get_next(ast);
                        }
                    }
                    return;
                }
                Token::DO
                | Token::WHILE
                | Token::WITH
                | Token::IF
                | Token::LABEL
                | Token::TRY
                | Token::SWITCH
                | Token::CASE
                | Token::DEFAULT_CASE => {}
                _ => return,
            }
            let mut c = n.get_first_child(ast);
            while let Some(cur) = c {
                scan(this, ast, cur, in_block_scope, shadowed);
                c = cur.get_next(ast);
            }
        }
        let mut c = root.get_first_child(ast);
        while let Some(cur) = c {
            scan(self, ast, cur, true, shadowed);
            c = cur.get_next(ast);
        }
    }

    /// Pushes candidate-matching block-scoped declarations (`LET`/`CONST`/`FUNCTION`/`CLASS`/
    /// `CATCH`) directly owned by block scope root `root`.
    fn push_block_shadows(&self, ast: &Ast, root: NodeId, shadowed: &mut ShadowStack) {
        if self.candidate_mask == 0 {
            return;
        }
        fn scan(this: &RenameGlobalVars<'_>, ast: &Ast, n: NodeId, shadowed: &mut ShadowStack) {
            match n.get_token(ast) {
                Token::LET | Token::CONST => {
                    this.push_lhs_shadows(ast, n, shadowed);
                }
                Token::FUNCTION => {
                    if !NodeUtil::is_function_expression(ast, n)
                        && let Some(fn_name) = n.get_first_child(ast)
                        && fn_name.is_name(ast)
                        && !fn_name.get_string_ref(ast).is_empty()
                    {
                        this.push_shadow_if_candidate(fn_name.get_string(ast), shadowed);
                    }
                }
                Token::CLASS => {
                    if !NodeUtil::is_class_expression(ast, n)
                        && let Some(class_name) = n.get_first_child(ast)
                        && class_name.is_name(ast)
                        && !class_name.get_string_ref(ast).is_empty()
                    {
                        this.push_shadow_if_candidate(class_name.get_string(ast), shadowed);
                    }
                }
                Token::CATCH => {
                    this.push_lhs_shadows(ast, n, shadowed);
                    if let Some(block) = n.get_second_child(ast)
                        && !NodeUtil::creates_block_scope(ast, block)
                    {
                        let mut c = block.get_first_child(ast);
                        while let Some(cur) = c {
                            scan(this, ast, cur, shadowed);
                            c = cur.get_next(ast);
                        }
                    }
                }
                Token::DO
                | Token::WHILE
                | Token::WITH
                | Token::IF
                | Token::LABEL
                | Token::TRY
                | Token::SWITCH
                | Token::CASE
                | Token::DEFAULT_CASE => {
                    let mut c = n.get_first_child(ast);
                    while let Some(cur) = c {
                        scan(this, ast, cur, shadowed);
                        c = cur.get_next(ast);
                    }
                }
                Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY
                    if !NodeUtil::creates_block_scope(ast, n)
                        && NodeUtil::is_shallow_statement_tree(ast, Some(n)) =>
                {
                    let mut c = n.get_first_child(ast);
                    while let Some(cur) = c {
                        scan(this, ast, cur, shadowed);
                        c = cur.get_next(ast);
                    }
                }
                _ => {}
            }
        }
        let mut c = root.get_first_child(ast);
        while let Some(cur) = c {
            scan(self, ast, cur, shadowed);
            c = cur.get_next(ast);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_children_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        parent: NodeId,
        change_scope: NodeId,
        input: &Option<crate::compiler_input::CompilerInput>,
        top_level_vars: &LookupSet<JsString>,
        shadowed: &mut ShadowStack,
    ) {
        let mut child = parent.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.walk_node_direct(
                compiler,
                c,
                Some(parent),
                change_scope,
                input,
                top_level_vars,
                shadowed,
            );
            child = next;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_node_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        change_scope: NodeId,
        input: &Option<crate::compiler_input::CompilerInput>,
        top_level_vars: &LookupSet<JsString>,
        shadowed: &mut ShadowStack,
    ) {
        match n.get_token(compiler) {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::THIS
            | Token::EMPTY
            | Token::SUPER
            | Token::REGEXP
            | Token::BIGINT => {
                if n.get_jsdoc_info_ref(compiler).is_some() {
                    self.visit_direct(
                        compiler,
                        n,
                        parent,
                        change_scope,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                return;
            }
            Token::FUNCTION => {
                let fn_name = n.get_first_child(compiler).unwrap();
                let params = fn_name.get_next(compiler).unwrap();
                let body = params.get_next(compiler).unwrap();
                let is_expr = NodeUtil::is_function_expression(compiler, n);
                if !is_expr {
                    self.walk_node_direct(
                        compiler,
                        fn_name,
                        Some(n),
                        change_scope,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                let fn_mark = shadowed.mark();
                if is_expr
                    && fn_name.is_name(compiler)
                    && !fn_name.get_string_ref(compiler).is_empty()
                {
                    self.push_shadow_if_candidate(fn_name.get_string(compiler), shadowed);
                }
                if !n.is_arrow_function(compiler) {
                    self.push_shadow_if_candidate(ARGUMENTS_JS_STRING.clone(), shadowed);
                }
                self.push_lhs_shadows(&compiler.ast, params, shadowed);
                if is_expr {
                    self.walk_node_direct(
                        compiler,
                        fn_name,
                        Some(n),
                        n,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                self.walk_node_direct(
                    compiler,
                    params,
                    Some(n),
                    n,
                    input,
                    top_level_vars,
                    shadowed,
                );
                let body_mark = shadowed.mark();
                if body.is_block(compiler) {
                    self.push_hoist_shadows(&compiler.ast, body, shadowed);
                    self.walk_children_direct(compiler, body, n, input, top_level_vars, shadowed);
                    self.visit_direct(compiler, body, Some(n), n, input, top_level_vars, shadowed);
                } else {
                    self.walk_node_direct(
                        compiler,
                        body,
                        Some(n),
                        n,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                shadowed.truncate(body_mark);
                shadowed.truncate(fn_mark);
                self.visit_direct(
                    compiler,
                    n,
                    parent,
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let members = extends_clause.get_next(compiler).unwrap();
                let is_expr = NodeUtil::is_class_expression(compiler, n);
                self.walk_node_direct(
                    compiler,
                    extends_clause,
                    Some(n),
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                if !is_expr {
                    self.walk_node_direct(
                        compiler,
                        class_name,
                        Some(n),
                        change_scope,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                let class_mark = shadowed.mark();
                if is_expr
                    && class_name.is_name(compiler)
                    && !class_name.get_string_ref(compiler).is_empty()
                {
                    self.push_shadow_if_candidate(class_name.get_string(compiler), shadowed);
                    self.walk_node_direct(
                        compiler,
                        class_name,
                        Some(n),
                        change_scope,
                        input,
                        top_level_vars,
                        shadowed,
                    );
                }
                // Walk CLASS_MEMBERS: computed keys first, then member values (mirroring
                // `NodeTraversal::traverse_class_members`).
                let mut m = members.get_first_child(compiler);
                while let Some(member) = m {
                    let next_m = member.get_next(compiler);
                    if matches!(
                        member.get_token(compiler),
                        Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF
                    ) {
                        let key = member.get_first_child(compiler).unwrap();
                        self.walk_node_direct(
                            compiler,
                            key,
                            Some(member),
                            change_scope,
                            input,
                            top_level_vars,
                            shadowed,
                        );
                    }
                    m = next_m;
                }
                let mut m = members.get_first_child(compiler);
                while let Some(member) = m {
                    let next_m = member.get_next(compiler);
                    match member.get_token(compiler) {
                        Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF => {
                            if let Some(val) = member.get_second_child(compiler) {
                                self.walk_node_direct(
                                    compiler,
                                    val,
                                    Some(member),
                                    change_scope,
                                    input,
                                    top_level_vars,
                                    shadowed,
                                );
                            }
                            self.visit_direct(
                                compiler,
                                member,
                                Some(members),
                                change_scope,
                                input,
                                top_level_vars,
                                shadowed,
                            );
                        }
                        Token::BLOCK => {
                            // Class static block creates a hoist scope.
                            let mark = shadowed.mark();
                            self.push_hoist_shadows(&compiler.ast, member, shadowed);
                            self.walk_children_direct(
                                compiler,
                                member,
                                change_scope,
                                input,
                                top_level_vars,
                                shadowed,
                            );
                            self.visit_direct(
                                compiler,
                                member,
                                Some(members),
                                change_scope,
                                input,
                                top_level_vars,
                                shadowed,
                            );
                            shadowed.truncate(mark);
                        }
                        _ => {
                            self.walk_node_direct(
                                compiler,
                                member,
                                Some(members),
                                change_scope,
                                input,
                                top_level_vars,
                                shadowed,
                            );
                        }
                    }
                    m = next_m;
                }
                self.visit_direct(
                    compiler,
                    members,
                    Some(n),
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                shadowed.truncate(class_mark);
                self.visit_direct(
                    compiler,
                    n,
                    parent,
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                return;
            }
            Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
                if !(n.is_block(compiler) && parent.is_some_and(|p| p.is_function(compiler)))
                    && NodeUtil::creates_block_scope(compiler, n) =>
            {
                let mark = shadowed.mark();
                self.push_block_shadows(&compiler.ast, n, shadowed);
                self.walk_children_direct(
                    compiler,
                    n,
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                self.visit_direct(
                    compiler,
                    n,
                    parent,
                    change_scope,
                    input,
                    top_level_vars,
                    shadowed,
                );
                shadowed.truncate(mark);
                return;
            }
            _ => {}
        }
        self.walk_children_direct(compiler, n, change_scope, input, top_level_vars, shadowed);
        self.visit_direct(
            compiler,
            n,
            parent,
            change_scope,
            input,
            top_level_vars,
            shadowed,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_direct(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        change_scope: NodeId,
        input: &Option<crate::compiler_input::CompilerInput>,
        top_level_vars: &LookupSet<JsString>,
        shadowed: &ShadowStack,
    ) {
        if let Some(info) = n.get_jsdoc_info_ref(compiler) {
            let type_nodes = info.get_type_nodes();
            if !type_nodes.is_empty() {
                for type_node in type_nodes {
                    self.fix_type_node_direct(
                        compiler,
                        type_node,
                        change_scope,
                        top_level_vars,
                        shadowed,
                    );
                }
            }
        }
        if n.is_name(compiler) {
            let name_ref = n.get_string_ref(compiler);
            let bit = Self::name_bit(name_ref);
            if (self.candidate_mask & bit) == 0
                || !self.candidate_names.contains(name_ref)
                || shadowed.contains(name_ref, bit)
            {
                return;
            }
            let name = n.get_string(compiler);
            if top_level_vars.contains(&name) {
                let new_name = if let Some(cached) = self.renamed_locals.get(&name) {
                    cached.clone()
                } else {
                    let suffix = self.global_name_suffix.get_or_insert_with(|| {
                        JsString::from("$$").concat(
                            &ModuleRenaming::get_global_name(
                                compiler,
                                self.this_module.metadata(),
                                None,
                            )
                            .join(compiler),
                        )
                    });
                    let built = name.concat(suffix);
                    self.renamed_locals.insert(name.clone(), built.clone());
                    built
                };
                if new_name == "goog" {
                    self.saw_goog = true;
                }
                n.set_string(compiler, new_name);
                n.set_original_name(compiler, Some(name));
                let cs = if parent.is_some_and(|p| p.is_function(compiler)) {
                    parent.unwrap()
                } else {
                    change_scope
                };
                compiler.report_change_to_change_scope(cs);
                if NodeUtil::is_declaration_l_value(compiler, n) {
                    self.outer.declare_global_variable_direct(
                        compiler,
                        n,
                        Some(self.script),
                        input.clone(),
                    );
                }
            } else if let Some(binding) = self.this_module.bound_names().get(&name).cloned() {
                let replacement = self.replace(compiler, n, &binding);
                if !binding.metadata().is_es6_module()
                    || (replacement.is_name(compiler)
                        && replacement.get_string_ref(compiler) == "goog")
                {
                    self.saw_goog = true;
                }
                let parent = parent.unwrap();
                if replacement.is_name(compiler)
                    && parent.is_call(compiler)
                    && parent.get_first_child(compiler) == Some(n)
                    && parent.get_boolean_prop(compiler, NodeId::FREE_CALL)
                {
                    parent.put_boolean_prop(compiler, NodeId::FREE_CALL, true);
                }
                if NodeUtil::is_declaration_l_value(compiler, n) {
                    self.outer.declare_global_variable_direct(
                        compiler,
                        n,
                        Some(self.script),
                        input.clone(),
                    );
                }
                compiler.report_change_to_change_scope(change_scope);
            }
        }
    }

    fn fix_type_node_direct(
        &self,
        compiler: &mut AbstractCompiler,
        type_node: NodeId,
        change_scope: NodeId,
        top_level_vars: &LookupSet<JsString>,
        shadowed: &ShadowStack,
    ) {
        let outer = self.outer;
        if type_node.is_string_lit(compiler) {
            let this_module = &self.this_module;
            let name = type_node.get_string(compiler);
            let dot = name.index_of_char(b'.' as u16);
            let candidate = if dot < 0 {
                let bit = Self::name_bit(&name);
                (self.candidate_mask & bit) != 0
                    && self.candidate_names.contains(&name)
                    && !shadowed.contains(&name, bit)
            } else {
                let base = name.substring(0, dot as usize);
                let bit = Self::name_bit(&base);
                (self.candidate_mask & bit) != 0
                    && self.candidate_names.contains(&base)
                    && !shadowed.contains(&base, bit)
            };
            if candidate {
                let splitted = dot_splitter_split_to_list(&name, 0);
                let base_name = splitted[0].clone();
                let rest = if splitted.len() > 1 {
                    name.substring_from(base_name.length())
                } else {
                    JsString::from("")
                };
                if top_level_vars.contains(&base_name) {
                    let new_name = ModuleRenaming::get_global_name_of_es_module_local_variable(
                        compiler,
                        this_module.metadata(),
                        &base_name,
                    )
                    .join(compiler)
                    .concat(&rest);
                    if name != new_name {
                        type_node.set_string(compiler, new_name);
                        type_node.set_original_name(compiler, Some(name.clone()));
                        compiler.report_change_to_change_scope(change_scope);
                    }
                } else if let Some(binding) = this_module.bound_names().get(&base_name) {
                    let global_name = ModuleRenaming::get_global_name_for_js_doc(
                        compiler,
                        outer
                            .module_map
                            .as_ref()
                            .expect("java.lang.NullPointerException"),
                        binding,
                        &splitted[1..],
                    );
                    if name != global_name {
                        type_node.set_string(compiler, global_name);
                        type_node.set_original_name(compiler, Some(name.clone()));
                        compiler.report_change_to_change_scope(change_scope);
                    }
                }
            }
            type_node.set_original_name(compiler, Some(name));
        }

        let mut child = type_node.get_first_child(compiler);
        while let Some(c) = child {
            self.fix_type_node_direct(compiler, c, change_scope, top_level_vars, shadowed);
            child = c.get_next(compiler);
        }
    }

    // port: Es6RewriteModules.RenameGlobalVars#maybeSetNewName
    fn maybe_set_new_name(
        &self,
        t: &mut NodeTraversal<'_>,
        node: NodeId,
        name: &JsString,
        new_name: &JsString,
    ) {
        if name != new_name {
            node.set_string(t, new_name.clone());
            node.set_original_name(t, Some(name.clone()));
            t.report_code_change();
        }
    }
}

impl FocusedCallback for RenameGlobalVars<'_> {
    /// `visit` acts on the types in JSDoc and on the names in `candidate_names`, which
    /// `shouldTraverse` collected at the script; it notes a `goog`.
    fn mark_script(&mut self, ast: &Ast, script: NodeId, marks: &mut PathMarks) {
        static ALL: TokenSet = TokenSet::ALL;
        script.skim_subtree(ast, &ALL, |n, token| {
            let acts = (token == Token::NAME && {
                let name = n.get_string_ref(ast);
                self.is_candidate(name) || name == "goog"
            }) || n
                .get_jsdoc_info_ref(ast)
                .is_some_and(|info| !info.get_type_nodes().is_empty());
            if acts {
                marks.mark_path(ast, n);
            }
            true
        });
    }

    fn results(&self, _t: &mut NodeTraversal<'_>) -> usize {
        self.saw_goog.into()
    }
}

impl Callback for RenameGlobalVars<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        if n == self.script {
            self.init_candidates(t);
        }
        true
    }

    // port: Es6RewriteModules.RenameGlobalVars#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        // Rust-only (performance divergence): borrow `JSDocInfo` and skip cloning `Arc<JSDocInfo>`
        // when the node has no type nodes (common for `@fileoverview`, `@const`, `@private`, etc.).
        let type_nodes: Option<Vec<NodeId>> = n.get_jsdoc_info_ref(t).and_then(|info| {
            let nodes = info.get_type_nodes();
            if nodes.is_empty() { None } else { Some(nodes) }
        });
        if let Some(type_nodes) = type_nodes {
            for type_node in type_nodes {
                self.fix_type_node(t, type_node);
            }
        }

        if n.is_name(t) {
            let name_ref = n.get_string_ref(t);
            if name_ref == "goog" {
                self.saw_goog = true;
            }
            if !self.is_candidate(name_ref) {
                return;
            }
            let name = n.get_string(t);

            let scope = t.get_scope();
            let var = scope.get_var(t.get_compiler(), &name);
            if var.is_some_and(|var| var.is_global(t.get_compiler())) {
                // Avoid polluting the global namespace.
                // `ModuleRenaming#getGlobalNameOfEsModuleLocalVariable`, from the suffix.
                let suffix = self.global_name_suffix.get_or_insert_with(|| {
                    JsString::from("$$").concat(
                        &ModuleRenaming::get_global_name(t, self.this_module.metadata(), None)
                            .join(t),
                    )
                });
                let new_name = name.concat(suffix);
                debug_assert_eq!(
                    new_name,
                    ModuleRenaming::get_global_name_of_es_module_local_variable(
                        t,
                        self.this_module.metadata(),
                        &name,
                    )
                    .join(t)
                );
                if new_name == "goog" {
                    self.saw_goog = true;
                }
                n.set_string(t, new_name);
                n.set_original_name(t, Some(name));
                t.report_code_change_at_node(n);
                if NodeUtil::is_declaration_l_value(t, n) {
                    self.outer.declare_global_variable(n, t);
                }
            } else if var.is_none() && self.this_module.bound_names().contains_key(&name) {
                // Imports have been detached, so they won't show up in scope. Thus if we have a
                // variable not in scope that shares the name of an import it is the import.
                let source_name = t.get_source_name();
                self.outer
                    .maybe_add_alias_to_symbol_table(t, n, source_name.as_deref());
                let binding = self.this_module.bound_names().get(&name).unwrap().clone();

                let replacement = self.replace(t.get_compiler(), n, &binding);
                if !binding.metadata().is_es6_module()
                    || (replacement.is_name(t) && replacement.get_string_ref(t) == "goog")
                {
                    self.saw_goog = true;
                }

                // `n.x()` may become `foo()`
                let parent = parent.unwrap();
                if replacement.is_name(t)
                    && parent.is_call(t)
                    && parent.get_first_child(t) == Some(n)
                    && parent.get_boolean_prop(t, NodeId::FREE_CALL)
                {
                    parent.put_boolean_prop(t, NodeId::FREE_CALL, true);
                }

                if NodeUtil::is_declaration_l_value(t, n) {
                    self.outer.declare_global_variable(n, t);
                }
                t.report_code_change();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::compiler_options::CompilerOptions;
    use crate::gather_module_metadata::GatherModuleMetadata;
    use crate::modules::module_map_creator::ModuleMapCreator;
    use crate::source_file::SourceFile;

    #[test]
    fn direct_rename_handles_anon_class_shadowing_and_incremental_getters() {
        let mod_a = r#"
            export let count = 1;
            export function inc() { count++; }
            const Anon = class {
                m(count) { return count + 1; }
            };
            export {Anon};
        "#;
        let mod_b = r#"
            import * as ns from './a.js';
            console.log(ns.count, ns.Anon);
        "#;
        let mut compiler = Compiler::new();
        let opts = CompilerOptions::new();
        let a = Arc::new(SourceFile::from_code("a.js", mod_a));
        let b = Arc::new(SourceFile::from_code("b.js", mod_b));
        compiler.init(&[], &[a, b], opts);
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();

        GatherGetterAndSetterProperties::update(&mut compiler, externs, root);
        GatherModuleMetadata::new(false, crate::deps::module_loader::ResolutionMode::BROWSER)
            .process(&mut compiler, externs, root);
        let metadata_map = compiler.get_module_metadata_map().unwrap().clone();
        ModuleMapCreator::new(metadata_map.clone()).process(&mut compiler, externs, root);
        let module_map = compiler.get_module_map().unwrap().clone();

        let mut pass = Es6RewriteModules::new(
            &mut compiler,
            Some(metadata_map),
            Some(module_map),
            None,
            None,
        );
        pass.process(&mut compiler, externs, root);

        // Incremental AccessorSummary must match full GatherGetterAndSetterProperties::update.
        let incremental = compiler.get_accessor_summary().unwrap().clone();
        assert!(
            incremental
                .get_accessors()
                .get(&JsString::from("count"))
                .is_some_and(|k| k.has_getter())
        );
        GatherGetterAndSetterProperties::update(&mut compiler, externs, root);
        let fresh = compiler.get_accessor_summary().unwrap();
        assert_eq!(
            incremental.get_accessors().len(),
            fresh.get_accessors().len()
        );
        for (k, v) in incremental.get_accessors() {
            assert_eq!(fresh.get_accessors().get(k), Some(v), "mismatch for {k}");
        }
    }
}
