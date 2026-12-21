/*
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
//   src/com/google/javascript/jscomp/InjectTranspilationRuntimeLibraries.java.

//! Injects JS library code that may be needed by the transpiled form of the input source code.
//! Port of `InjectTranspilationRuntimeLibraries.java`.
//!
//! The intention here is to add anything that could be needed and rely on `RemoveUnusedCode` to
//! remove the parts that don't end up getting used. This pass should run before type checking so
//! the type checking code can add type information to the injected JavaScript for checking and
//! optimization purposes.
//!
//! TODO(b/120486392): consider merging this pass with `InjectRuntimeLibraries` and
//! `RewritePolyfills`.
use crate::js::runtime_js_lib_manager::RuntimeJsLibManager;
use crate::{
    abstract_compiler::AbstractCompiler,
    compiler_pass::CompilerPass,
    convert_to_dotted_properties::{QuickPassFastMode, quick_pass_fast_mode},
    node_util::NodeUtil,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    node::{Ast, NodeId},
    token::Token,
};
use std::{
    cell::Cell,
    sync::{Arc, Mutex},
};

// port: InjectTranspilationRuntimeLibraries
pub struct InjectTranspilationRuntimeLibraries {
    runtime_libs: Arc<Mutex<RuntimeJsLibManager>>,
    injected_class_extends_libraries: bool,
    injected_global_for_proto_field: bool,
    should_instrument_async_context: bool,
}

impl InjectTranspilationRuntimeLibraries {
    // port: InjectTranspilationRuntimeLibraries#InjectTranspilationRuntimeLibraries(AbstractCompiler)
    pub fn new(compiler: &mut AbstractCompiler) -> Self {
        let should_instrument_async_context = compiler.get_options().get_instrument_async_context();
        Self::new_with_instrument_async_context(compiler, should_instrument_async_context)
    }

    // port: InjectTranspilationRuntimeLibraries#InjectTranspilationRuntimeLibraries(AbstractCompiler,boolean)
    pub fn new_with_instrument_async_context(
        compiler: &mut AbstractCompiler,
        should_instrument_async_context: bool,
    ) -> Self {
        Self {
            runtime_libs: compiler.get_runtime_js_lib_manager(),
            injected_class_extends_libraries: false,
            injected_global_for_proto_field: false,
            should_instrument_async_context,
        }
    }

    /// `runtimeLibs.injectLibForField(fieldName)`.
    fn inject_lib_for_field(&self, compiler: &mut AbstractCompiler, field_name: &str) {
        self.runtime_libs
            .lock()
            .unwrap()
            .inject_lib_for_field(compiler, field_name);
    }

    // port: InjectTranspilationRuntimeLibraries#getScriptFeatures
    fn get_script_features(ast: &Ast, script: NodeId) -> FeatureSet {
        let features = NodeUtil::get_feature_set_of_script(ast, script);
        features.unwrap_or(FeatureSet::ES3)
    }

    /// The visitor body of `checkForClassExtends`. Java injects the three libraries from inside
    /// the `NodeUtil.visitPostOrder` visitor; a Rust visitor only sees the `Ast`, so it records
    /// the class here and [`Self::check_for_class_extends`] injects right after the traversal.
    /// Nothing else happens in between, and once `injectedClassExtendsLibraries` is set the rest
    /// of the Java traversal neither descends nor acts, so the effect is the same.
    // port: InjectTranspilationRuntimeLibraries#checkForClassExtends
    fn check_for_class_extends_visit(
        injected_class_extends_libraries: &Cell<bool>,
        ast: &Ast,
        n: NodeId,
    ) {
        if !n.is_class(ast) {
            return;
        }
        // This is technically an optimization - we could just always inject these when we see
        // Feature.CLASSES. That's fine for real code, but just makes some unit testing
        // harder because more runtime libraries are injected.
        let superclass = n.get_second_child(ast).unwrap();
        if !injected_class_extends_libraries.get() && !superclass.is_empty(ast) {
            injected_class_extends_libraries.set(true);
        }
    }

    fn has_class_extends_candidates(compiler: &mut AbstractCompiler, root: NodeId) -> bool {
        compiler
            .ast
            .with_token_candidates(&[Token::CLASS], |ast, nodes| {
                for &n in nodes {
                    if !n.is_class(ast) {
                        continue;
                    }
                    let superclass = n.get_second_child(ast).unwrap();
                    if superclass.is_empty(ast) {
                        continue;
                    }
                    // Verify `n` is attached under `root` (excludes detached nodes and externs).
                    let mut cur = Some(n);
                    while let Some(c) = cur {
                        if c == root {
                            return true;
                        }
                        cur = c.get_parent(ast);
                    }
                }
                false
            })
    }

    fn has_class_extends_legacy(&self, compiler: &mut AbstractCompiler, root: NodeId) -> bool {
        let injected = Cell::new(self.injected_class_extends_libraries);
        let found = Cell::new(false);
        NodeUtil::visit_post_order_with_predicate(
            compiler,
            root,
            &mut |ast: &mut Ast, n: NodeId| {
                let was_injected = injected.get();
                Self::check_for_class_extends_visit(&injected, ast, n);
                if !was_injected && injected.get() {
                    found.set(true);
                }
            },
            &|_, _| !injected.get(),
        );
        found.get()
    }

    /// `NodeUtil.visitPostOrder(root, this::checkForClassExtends, (unused) ->
    /// !this.injectedClassExtendsLibraries)`.
    // port: InjectTranspilationRuntimeLibraries#checkForClassExtends
    fn check_for_class_extends(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        used: FeatureSet,
    ) {
        if self.injected_class_extends_libraries {
            return;
        }
        let mode = quick_pass_fast_mode();
        let found = if mode == QuickPassFastMode::Off {
            self.has_class_extends_legacy(compiler, root)
        } else {
            let fast = used.contains(Feature::CLASSES)
                && Self::has_class_extends_candidates(compiler, root);
            if mode == QuickPassFastMode::Verify {
                let legacy = self.has_class_extends_legacy(compiler, root);
                assert_eq!(
                    fast, legacy,
                    "CLOSURE_RS_QUICK_PASSES_FAST=verify: InjectTranspilationRuntimeLibraries class extends mismatch"
                );
            }
            fast
        };
        if found {
            self.inject_lib_for_field(compiler, "$jscomp.construct");
            self.inject_lib_for_field(compiler, "$jscomp.inherits");
            // We must automatically generate the default constructor for descendent classes,
            // and those must call super(...arguments), so we end up injecting our own spread
            // expressions for such cases.
            self.inject_lib_for_field(compiler, "$jscomp.arrayFromIterable");
            self.injected_class_extends_libraries = true;
        }
    }

    // port: InjectTranspilationRuntimeLibraries#checkForClassProtoField
    fn check_for_class_proto_field_visit(
        injected_global_for_proto_field: &Cell<bool>,
        ast: &Ast,
        n: NodeId,
        transpile_public_class_fields: bool,
    ) {
        if injected_global_for_proto_field.get() {
            return;
        }
        // Match Es6NormalizeClasses.createObjectDotDefineProperty(), which only emits
        // `$jscomp.global.Object.defineProperty` when rewriting a "__proto__" class field.
        let needs_define_property = (n.is_member_field_def(ast)
            && n.get_string_ref(ast) == "__proto__"
            && (transpile_public_class_fields || (n.is_static_member(ast) && n.has_children(ast))))
            || (n.is_computed_field_def(ast)
                && NodeUtil::get_string_value(ast, n.get_first_child(ast).unwrap())
                    .is_some_and(|s| s == "__proto__")
                && (transpile_public_class_fields
                    || (n.is_static_member(ast) && n.has_two_children(ast))));
        if needs_define_property {
            injected_global_for_proto_field.set(true);
        }
    }

    // port: InjectTranspilationRuntimeLibraries#checkForClassProtoField
    fn check_for_class_proto_fields(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        transpile_public_class_fields: bool,
    ) {
        if self.injected_global_for_proto_field {
            return;
        }
        let injected = Cell::new(self.injected_global_for_proto_field);
        NodeUtil::visit_post_order_with_predicate(
            compiler,
            root,
            &mut |ast: &mut Ast, n: NodeId| {
                Self::check_for_class_proto_field_visit(
                    &injected,
                    ast,
                    n,
                    transpile_public_class_fields,
                );
            },
            &|_, _| !injected.get(),
        );
        if injected.get() {
            self.inject_lib_for_field(compiler, "$jscomp.global");
            self.injected_global_for_proto_field = true;
        }
    }
}

impl CompilerPass for InjectTranspilationRuntimeLibraries {
    // port: InjectTranspilationRuntimeLibraries#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let mut used = FeatureSet::ES3;
        let mut script = root.get_first_child(compiler);
        while let Some(s) = script {
            used = used.with_feature_set(Self::get_script_features(compiler, s));
            script = s.get_next(compiler);
        }

        let output_features = compiler.get_options().get_output_feature_set();

        // Check for references to class `extends` clauses
        if !output_features.contains(used) {
            self.check_for_class_extends(compiler, root, used);
        }

        let must_be_compiled_away = used.without_set(output_features);

        // We will need these runtime methods when we transpile, but we want the runtime
        // functions to be have JSType applied to it by the type inferrence.

        if must_be_compiled_away.contains(Feature::TEMPLATE_LITERALS) {
            self.inject_lib_for_field(compiler, "$jscomp.createTemplateTagFirstArg");
            self.inject_lib_for_field(compiler, "$jscomp.createTemplateTagFirstArgWithRaw");
        }

        if must_be_compiled_away.contains(Feature::COMPUTED_PROPERTIES)
            || (must_be_compiled_away.contains(Feature::CLASS_GETTER_SETTER)
                && !output_features.contains(Feature::COMPUTED_PROPERTIES))
        {
            // `Es6RewriteClass` rewrites a class getter/setter named `__proto__` into a computed
            // property `{['__proto__']: descriptor}`, which `LateEs6ToEs3Converter` then lowers
            // through `$jscomp.createDataProperty` when computed properties are not supported in
            // the output.
            self.inject_lib_for_field(compiler, "$jscomp.createDataProperty");
        }

        if must_be_compiled_away.contains(Feature::FOR_OF)
            || must_be_compiled_away.contains(Feature::ARRAY_DESTRUCTURING)
            || must_be_compiled_away.contains(Feature::OBJECT_PATTERN_REST)
        {
            // `makeIterator` isn't needed directly for `OBJECT_PATTERN_REST`, but when we
            // transpile a destructuring case that contains it, we transpile the entire
            // destructured assignment, which may also include `ARRAY_DESTRUCTURING`.
            self.inject_lib_for_field(compiler, "$jscomp.makeIterator");
        }

        if must_be_compiled_away.contains(Feature::FOR_OF)
            && !compiler
                .get_options()
                .get_assume_for_of_iterator_close_is_not_needed()
        {
            self.inject_lib_for_field(compiler, "$jscomp.iteratorClose");
        }

        if must_be_compiled_away.contains(Feature::ARRAY_PATTERN_REST) {
            self.inject_lib_for_field(compiler, "$jscomp.arrayFromIterator");
        }

        if must_be_compiled_away.contains(Feature::SPREAD_EXPRESSIONS) {
            // We must automatically generate the default constructor for descendent classes,
            // and those must call super(...arguments), so we end up injecting our own spread
            // expressions for such cases.
            self.inject_lib_for_field(compiler, "$jscomp.arrayFromIterable");
        }

        if (must_be_compiled_away.contains(Feature::OBJECT_LITERALS_WITH_SPREAD)
            || must_be_compiled_away.contains(Feature::OBJECT_PATTERN_REST))
            && !output_features.contains(FeatureSet::ES2015)
        {
            self.inject_lib_for_field(compiler, "$jscomp.assign");
        }

        if must_be_compiled_away.contains(Feature::CLASS_GETTER_SETTER) {
            self.inject_lib_for_field(compiler, "$jscomp.global");
        } else if used.contains(Feature::PUBLIC_CLASS_FIELDS) {
            let transpile_public_class_fields =
                must_be_compiled_away.contains(Feature::PUBLIC_CLASS_FIELDS);
            self.check_for_class_proto_fields(compiler, root, transpile_public_class_fields);
        }

        if must_be_compiled_away.contains(Feature::GENERATORS) {
            self.inject_lib_for_field(compiler, "$jscomp.generator.createGenerator");
            self.inject_lib_for_field(compiler, "$jscomp.generator.Context");
        }

        if must_be_compiled_away.contains(Feature::ASYNC_FUNCTIONS) {
            self.inject_lib_for_field(compiler, "$jscomp.asyncExecutePromiseGeneratorFunction");
            if !output_features.contains(Feature::GENERATORS) {
                self.inject_lib_for_field(compiler, "$jscomp.asyncExecutePromiseGeneratorProgram");
                self.inject_lib_for_field(compiler, "$jscomp.generator.Context");
            }
        }

        if must_be_compiled_away.contains(Feature::ASYNC_GENERATORS) {
            self.inject_lib_for_field(compiler, "$jscomp.asyncExecutePromiseGeneratorFunction");
            self.inject_lib_for_field(compiler, "$jscomp.AsyncGeneratorWrapper");
            self.inject_lib_for_field(compiler, "$jscomp.AsyncGeneratorWrapper$ActionRecord");
            self.inject_lib_for_field(
                compiler,
                "$jscomp.AsyncGeneratorWrapper$ActionEnum.AWAIT_VALUE",
            );
            self.inject_lib_for_field(
                compiler,
                "$jscomp.AsyncGeneratorWrapper$ActionEnum.YIELD_VALUE",
            );
            self.inject_lib_for_field(
                compiler,
                "$jscomp.AsyncGeneratorWrapper$ActionEnum.YIELD_STAR",
            );
            if !output_features.contains(Feature::GENERATORS) {
                self.inject_lib_for_field(compiler, "$jscomp.asyncExecutePromiseGeneratorProgram");
                self.inject_lib_for_field(compiler, "$jscomp.generator.Context");
            }
        }

        if must_be_compiled_away.contains(Feature::FOR_AWAIT_OF) {
            self.inject_lib_for_field(compiler, "$jscomp.makeAsyncIterator");
        }

        if must_be_compiled_away.contains(Feature::REST_PARAMETERS) {
            self.inject_lib_for_field(compiler, "$jscomp.getRestArguments");
        }

        if used.contains(Feature::PRIVATE_ELEMENTS)
            && must_be_compiled_away.contains(Feature::PRIVATE_ELEMENTS)
        {
            self.inject_lib_for_field(compiler, "$jscomp.PrivateMap");
        }

        if self.should_instrument_async_context
            // NOTE: async functions only matter for output features, since we don't bother
            // instrumenting them if they're being transpiled away.  Generators are relevant
            // regardless of whether they're transpiled or not.
            && (output_features.contains(Feature::ASYNC_FUNCTIONS)
                || used.contains(Feature::GENERATORS)
                || used.contains(Feature::ASYNC_GENERATORS))
        {
            self.inject_lib_for_field(compiler, "$jscomp.asyncContextStart");
        }
    }
}
