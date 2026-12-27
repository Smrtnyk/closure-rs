/*
 * Copyright 2010 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/OptimizeCalls.java.

//! Port of `OptimizeCalls.java`: a root pass that is a container for other passes that should
//! run with a single call graph (`OptimizeParameters`, `OptimizeReturns`, `DevirtualizeMethods`,
//! `PureFunctionIdentifier`).

use crate::abstract_compiler::AbstractCompiler;
use crate::accessor_summary::AccessorSummary;
use crate::coding_convention::CodingConvention;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::NodeTraversal;
use crate::node_util::NodeUtil;
use crate::parallel_parse::{
    parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
};
use crate::scope::ScopeId;
use crate::syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache};
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId, TokenSet};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

mod bundled_references;
use bundled_references::BundledReferences;

/// Rust-only (performance divergence): `CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=off|verify`
/// (default `on`) controls parallel candidate screening in `OptimizeParameters` and
/// `OptimizeReturns`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParallelScreenMode {
    Off,
    On,
    Verify,
}

static OPTCALLS_PARALLEL_SCREEN_MODE: std::sync::LazyLock<ParallelScreenMode> =
    std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN").as_deref() {
            Ok("off") => ParallelScreenMode::Off,
            Ok("verify") => ParallelScreenMode::Verify,
            _ => ParallelScreenMode::On,
        }
    });

#[inline]
pub(crate) fn optcalls_parallel_screen_mode() -> ParallelScreenMode {
    *OPTCALLS_PARALLEL_SCREEN_MODE
}

/// Java's `OptimizeCalls.CallGraphCompilerPass`. The compiler is passed explicitly
/// (DESIGN.md section 6) instead of being a field of the pass.
pub trait CallGraphCompilerPass {
    // port: OptimizeCalls.CallGraphCompilerPass#process
    fn process(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        references: &mut ReferenceMap,
    );
}

impl<F> CallGraphCompilerPass for F
where
    F: FnMut(&mut AbstractCompiler, NodeId, NodeId, &mut ReferenceMap),
{
    fn process(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        references: &mut ReferenceMap,
    ) {
        self(compiler, externs, root, references);
    }
}

pub struct OptimizeCalls {
    passes: Vec<Box<dyn CallGraphCompilerPass>>,
    consider_externs: bool,
    leave_out_unused_externs: bool,
}

pub struct Builder {
    // Java's `AbstractCompiler compiler` field: the pass never stores the compiler
    // (DESIGN.md section 6), so the builder records only that `setCompiler` was called, which
    // `build` checks like Java's `checkNotNull(compiler)`.
    compiler: bool,
    passes: Vec<Box<dyn CallGraphCompilerPass>>,
    consider_externs: Option<bool>, // Nullable to force users to specify a value.
    leave_out_unused_externs: bool,
}

impl Builder {
    // port: OptimizeCalls.Builder#setCompiler
    pub fn set_compiler(mut self, _compiler: &AbstractCompiler) -> Self {
        self.compiler = true;
        self
    }

    /// Sets whether or not to include references to extern names and properties in the
    /// [`ReferenceMap`] being generated.
    // port: OptimizeCalls.Builder#setConsiderExterns
    pub fn set_consider_externs(mut self, b: bool) -> Self {
        self.consider_externs = Some(b);
        self
    }

    /// Rust-only (performance divergence): lets the [`ReferenceMap`] lack references in the
    /// bundled externs that make no difference to PureFunctionIdentifier, the only pass this is
    /// for (`optimize_calls/bundled_references.rs`). See [`ReferenceMap::lacks_unused_externs`].
    pub fn leave_out_unused_externs(mut self, b: bool) -> Self {
        self.leave_out_unused_externs = b;
        self
    }

    // port: OptimizeCalls.Builder#addPass
    pub fn add_pass(mut self, pass: Box<dyn CallGraphCompilerPass>) -> Self {
        self.passes.push(pass);
        self
    }

    // port: OptimizeCalls.Builder#build
    pub fn build(self) -> OptimizeCalls {
        check_not_null!(self.compiler.then_some(()));
        let consider_externs = check_not_null!(self.consider_externs);

        let mut result = OptimizeCalls::new(self.passes, consider_externs);
        result.leave_out_unused_externs = self.leave_out_unused_externs;
        result
    }

    // port: OptimizeCalls.Builder#Builder
    fn new() -> Self {
        Self {
            compiler: false,
            passes: Vec::new(),
            consider_externs: None,
            leave_out_unused_externs: false,
        }
    }
}

impl OptimizeCalls {
    // port: OptimizeCalls#OptimizeCalls
    fn new(passes: Vec<Box<dyn CallGraphCompilerPass>>, consider_externs: bool) -> Self {
        Self {
            passes,
            consider_externs,
            leave_out_unused_externs: false,
        }
    }

    // port: OptimizeCalls#builder
    pub fn builder() -> Builder {
        Builder::new()
    }

    /// Delete getter and setter names from `references`.
    ///
    /// Accessor names are disqualified from being in the `ReferenceMap`. We don't intentionally
    /// collect them, but other properties may share the same names.
    // port: OptimizeCalls#eliminateAccessorsFrom
    fn eliminate_accessors_from(compiler: &AbstractCompiler, references: &mut ReferenceMap) {
        let accessor_summary = check_not_null!(compiler.get_accessor_summary());
        let accessors = accessor_summary.get_accessors();
        references
            .props
            .retain(|name, _| !accessors.contains_key(name));
    }

    /// Returns whether the provided name may be a candidate for call optimizations.
    // port: OptimizeCalls#mayBeOptimizableName
    pub fn may_be_optimizable_name(compiler: &AbstractCompiler, name: &JsString) -> bool {
        Self::may_be_optimizable_name_with_convention(compiler.get_coding_convention(), name)
    }

    /// Rust-only (performance divergence): `&dyn CodingConvention` variant of
    /// [`Self::may_be_optimizable_name`] for read-only parallel candidate screening.
    #[inline]
    pub(crate) fn may_be_optimizable_name_with_convention(
        coding_convention: &dyn CodingConvention,
        name: &JsString,
    ) -> bool {
        if coding_convention.is_exported_name(name) {
            return false;
        }

        // Avoid modifying a few special case functions. Specifically, $jscomp.inherits to
        // recognize 'inherits' calls. (b/27244988)
        if *name == NodeUtil::JSC_PROPERTY_NAME_FN
            || *name == "inherits"
            || *name == "$jscomp$inherits"
            || *name == "goog$inherits"
        {
            return false;
        }
        true
    }

    /// Returns whether the reference is a known non-aliasing reference.
    // port: OptimizeCalls#isAllowedReference
    pub fn is_allowed_reference(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_allowed_reference_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of [`Self::is_allowed_reference`] for
    /// read-only parallel candidate screening.
    pub(crate) fn is_allowed_reference_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        match parent.get_token(ast) {
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                // inspecting the properties is allowed.
                return parent.get_second_child(ast) == Some(n);
            }
            Token::INSTANCEOF | Token::TYPEOF | Token::IN => {
                return true;
            }
            Token::GETELEM | Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM => {
                // Calls escape the "this" value. a.foo() aliases "a" as "this" but general
                // property references do not.
                let grandparent = parent.get_parent(ast);
                if Some(n) == parent.get_first_child(ast)
                    && grandparent.is_some_and(|grandparent| {
                        grandparent.is_call(ast)
                            || grandparent.is_opt_chain_call(ast)
                            || grandparent.is_tagged_template_lit(ast)
                    })
                {
                    return false; // `a.foo()` or `a?.foo()` or `a?.[foo]()` or `a.foo`bar``
                }
                return true;
            }
            Token::CLASS => {
                if n.is_first_child_of(ast, Some(parent)) {
                    // class Name {
                    // this is a definition, not a read reference
                    return false;
                } else {
                    // class SubClass extends Name {
                    check_state!(
                        n.is_second_child_of(ast, Some(parent)),
                        "%s",
                        parent.to_string(ast)
                    );
                    // find the constructor
                    if NodeUtil::get_es6_class_constructor_member_function_def(ast, parent)
                        .is_none()
                    {
                        // The subclass has no explicit constructor, so `new SubClass()`
                        // implicitly calls `new Name(...arguments)`. This hidden call makes it
                        // harder to safely optimize the `Name` constructor, so we won't do it.
                        return false;
                    } else {
                        // We can still optimize the constructor of the class being extended as
                        // long as all child classes have explicit constructors, so we can see the
                        // `super()` calls in them and update them.
                        return true;
                    }
                }
            }
            _ => {
                if NodeUtil::is_name_declaration(ast, Some(parent)) && !n.has_children(ast) {
                    // allow "let x;"
                    return true;
                }
            }
        }
        false
    }
}

impl CompilerPass for OptimizeCalls {
    // port: OptimizeCalls#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Only global names are collected, which is insufficient if names have not been
        // normalized.
        check_state!(compiler.get_life_cycle_stage().is_normalized());

        if self.passes.is_empty() {
            return;
        }

        let accessor_summary = check_not_null!(compiler.get_accessor_summary()).clone();
        check_not_null!(compiler.get_extern_property_set_js());

        let mut references = ReferenceMap::new();
        references.lacks_unused_externs = self.leave_out_unused_externs && self.consider_externs;
        let (collected_meta, accessors_eliminated) = ReferenceMapBuilder::collect(
            compiler,
            externs,
            root,
            self.consider_externs,
            &accessor_summary,
            &mut references,
        );
        if !accessors_eliminated {
            Self::eliminate_accessors_from(compiler, &mut references);
        }

        for pass in &mut self.passes {
            pass.process(compiler, externs, root, &mut references);
        }
        // Rust-only (performance divergence): preserve the merged ReferenceMap + per-symbol
        // metadata across runs when `!consider_externs` and no pass mutated the map directly, so
        // subsequent runs reuse untouched symbols with zero re-merging or `Vec<NodeId>` copying.
        if !self.consider_externs {
            if let Some(meta) = collected_meta
                && !references.mutated_by_pass
            {
                compiler.optimize_calls_unit_cache.prev_merged = Some(PrevMergedState {
                    entries: meta.entries,
                    accessor_summary: Some(accessor_summary),
                    was_global_name: meta.is_global_name,
                    was_not_accessor_prop: meta.is_not_accessor_prop,
                    name_meta: meta.name_meta,
                    prop_meta: meta.prop_meta,
                    reference_map: references,
                });
            } else {
                compiler.optimize_calls_unit_cache.prev_merged = None;
            }
        }
    }
}

/// A reference map for global symbols and properties.
#[derive(Default)]
pub struct ReferenceMap {
    global_scope: Option<ScopeId>,
    names: IndexMap<JsString, Vec<NodeId>>,
    props: IndexMap<JsString, Vec<NodeId>>,
    /// Rust-only (performance divergence): set when a `CallGraphCompilerPass` obtains mutable
    /// access to `names`/`props` or inserts references directly, preventing incremental reuse.
    mutated_by_pass: bool,
    lacks_unused_externs: bool,
}

impl ReferenceMap {
    fn new() -> Self {
        Self::default()
    }

    /// Rust-only: whether references in the externs may be missing that make no difference to
    /// PureFunctionIdentifier (`Builder::leave_out_unused_externs`).
    pub(crate) fn lacks_unused_externs(&self) -> bool {
        self.lacks_unused_externs
    }

    /// Rust-only: the map with all references in the externs.
    pub(crate) fn with_all_externs(
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) -> Self {
        let accessor_summary = check_not_null!(compiler.get_accessor_summary()).clone();
        let mut references = Self::new();
        let (_, accessors_eliminated) = ReferenceMapBuilder::collect(
            compiler,
            externs,
            root,
            true,
            &accessor_summary,
            &mut references,
        );
        if !accessors_eliminated {
            OptimizeCalls::eliminate_accessors_from(compiler, &mut references);
        }
        references
    }

    // port: OptimizeCalls.ReferenceMap#addReference
    fn add_reference(data: &mut IndexMap<JsString, Vec<NodeId>>, name: JsString, n: NodeId) {
        let refs = data.entry(name).or_default();
        refs.push(n);
    }

    // port: OptimizeCalls.ReferenceMap#addNameReference
    pub fn add_name_reference(&mut self, name: JsString, n: NodeId) {
        self.mutated_by_pass = true;
        Self::add_reference(&mut self.names, name, n);
    }

    // port: OptimizeCalls.ReferenceMap#addPropReference
    pub fn add_prop_reference(&mut self, name: JsString, n: NodeId) {
        self.mutated_by_pass = true;
        Self::add_reference(&mut self.props, name, n);
    }

    // port: OptimizeCalls.ReferenceMap#getGlobalScope
    pub fn get_global_scope(&self) -> Option<ScopeId> {
        self.global_scope
    }

    // port: OptimizeCalls.ReferenceMap#getNameReferences
    pub fn get_name_references(&self) -> &IndexMap<JsString, Vec<NodeId>> {
        &self.names
    }

    // port: OptimizeCalls.ReferenceMap#getPropReferences
    pub fn get_prop_references(&self) -> &IndexMap<JsString, Vec<NodeId>> {
        &self.props
    }

    /// Mutable access to the entries behind `getNameReferences()`: Java hands out the live
    /// `entrySet()` view, whose `ArrayList` values callers may modify.
    pub fn get_name_references_mut(&mut self) -> &mut IndexMap<JsString, Vec<NodeId>> {
        self.mutated_by_pass = true;
        &mut self.names
    }

    /// Mutable access to the entries behind `getPropReferences()` (see
    /// [`ReferenceMap::get_name_references_mut`]).
    pub fn get_prop_references_mut(&mut self) -> &mut IndexMap<JsString, Vec<NodeId>> {
        self.mutated_by_pass = true;
        &mut self.props
    }

    /// Given a set of references, returns the set of known definitions; specifically, those of
    /// the form: `function x() { }` or `x = ...;`
    ///
    /// The result is Java's `ImmutableListMultimap`: keys in first-insertion order, each with its
    /// values in insertion order. A definition site with no function is not a key.
    // port: OptimizeCalls.ReferenceMap#getFunctionNodes
    pub fn get_function_nodes(
        compiler: &AbstractCompiler,
        definition_sites: &[NodeId],
    ) -> IndexMap<NodeId, Vec<NodeId>> {
        Self::get_function_nodes_ast(compiler, definition_sites)
    }

    /// Rust-only (performance divergence): `&Ast` variant of [`Self::get_function_nodes`].
    pub(crate) fn get_function_nodes_ast(
        ast: &Ast,
        definition_sites: &[NodeId],
    ) -> IndexMap<NodeId, Vec<NodeId>> {
        let mut result: IndexMap<NodeId, Vec<NodeId>> = IndexMap::<_, _>::default();
        for &def in definition_sites {
            let fns = Self::definition_function_nodes_for_ast(ast, def);
            if !fns.is_empty() {
                result.entry(def).or_default().extend(fns);
            }
        }
        result
    }

    /// Rust-only (performance divergence): appends all function nodes defined by
    /// `definition_sites` directly into `out` without allocating an intermediate `IndexMap`.
    /// Every `NodeId` in a `ReferenceMap` entry is distinct, so the resulting order matches
    /// `get_function_nodes(...).values().flatten()`.
    pub(crate) fn collect_function_nodes_ast(
        ast: &Ast,
        definition_sites: &[NodeId],
        out: &mut Vec<NodeId>,
    ) {
        out.clear();
        for &def in definition_sites {
            Self::push_definition_function_nodes_for_ast(ast, def, out);
        }
    }

    /// Collects potential definition FUNCTIONs associated with a method definition site.
    // port: OptimizeCalls.ReferenceMap#definitionFunctionNodesFor
    #[allow(clippy::collapsible_match)] // Retain Java control flow.
    fn definition_function_nodes_for_ast(ast: &Ast, definition_site: NodeId) -> Vec<NodeId> {
        let mut fns = Vec::new();
        Self::push_definition_function_nodes_for_ast(ast, definition_site, &mut fns);
        fns
    }

    #[allow(clippy::collapsible_match)] // Retain Java control flow.
    pub(crate) fn push_definition_function_nodes_for_ast(
        ast: &Ast,
        definition_site: NodeId,
        fns: &mut Vec<NodeId>,
    ) {
        if definition_site.is_getter_def(ast) || definition_site.is_setter_def(ast) {
            // TODO(nickreid): Support getters and setters. Ignore them for now since they aren't
            // "called".
            return;
        }

        // Ignore detached nodes.
        let Some(parent) = definition_site.get_parent(ast) else {
            return;
        };

        match parent.get_token(ast) {
            Token::CLASS => {
                if definition_site.is_first_child_of(ast, Some(parent)) {
                    let constructor_fn_def =
                        NodeUtil::get_es6_class_constructor_member_function_def(ast, parent);
                    if let Some(constructor_fn_def) = constructor_fn_def {
                        fns.push(constructor_fn_def.get_only_child(ast));
                    }
                }
            }
            Token::FUNCTION => fns.push(parent),
            Token::CLASS_MEMBERS => {
                if definition_site.is_member_function_def(ast) {
                    fns.push(definition_site.get_last_child(ast).unwrap());
                } else {
                    check_argument!(
                        definition_site.is_member_field_def(ast),
                        "%s",
                        definition_site.to_string(ast)
                    );
                    let value = definition_site.get_first_child(ast);
                    if let Some(value) = value {
                        Self::add_value_function_nodes_ast(ast, fns, value);
                    }
                }
            }
            Token::OBJECTLIT => {
                check_argument!(
                    definition_site.is_string_key(ast)
                        || definition_site.is_member_function_def(ast),
                    "%s",
                    definition_site.to_string(ast)
                );
                Self::add_value_function_nodes_ast(
                    ast,
                    fns,
                    definition_site.get_last_child(ast).unwrap(),
                );
            }
            Token::ASSIGN => {
                // Only a candidate if the assign isn't consumed.
                let target = parent.get_first_child(ast).unwrap();
                let value = parent.get_last_child(ast).unwrap();
                if definition_site == target {
                    Self::add_value_function_nodes_ast(ast, fns, value);
                }
            }
            Token::CONST | Token::LET | Token::VAR => {
                if definition_site.is_name(ast) && definition_site.has_children(ast) {
                    Self::add_value_function_nodes_ast(
                        ast,
                        fns,
                        definition_site.get_first_child(ast).unwrap(),
                    );
                }
            }
            _ => {}
        }
    }

    // port: OptimizeCalls.ReferenceMap#addValueFunctionNodes
    fn add_value_function_nodes_ast(ast: &Ast, fns: &mut Vec<NodeId>, n: NodeId) {
        // TODO(johnlenz): add member definitions
        match n.get_token(ast) {
            Token::CLASS => {
                let constructor_fn_def =
                    NodeUtil::get_es6_class_constructor_member_function_def(ast, n);
                if let Some(constructor_fn_def) = constructor_fn_def {
                    fns.push(constructor_fn_def.get_only_child(ast));
                }
            }
            Token::FUNCTION => fns.push(n),
            Token::HOOK => {
                Self::add_value_function_nodes_ast(ast, fns, n.get_second_child(ast).unwrap());
                Self::add_value_function_nodes_ast(ast, fns, n.get_last_child(ast).unwrap());
            }
            Token::OR | Token::AND | Token::COALESCE => {
                Self::add_value_function_nodes_ast(ast, fns, n.get_first_child(ast).unwrap());
                Self::add_value_function_nodes_ast(ast, fns, n.get_last_child(ast).unwrap());
            }
            Token::CAST | Token::COMMA => {
                Self::add_value_function_nodes_ast(ast, fns, n.get_last_child(ast).unwrap())
            }
            _ => {
                // do nothing.
            }
        }
    }

    /// Whether the provided node acts as the target function in a new or call or optional chain
    /// call expression including .call expressions. For example, returns true for 'x' in
    /// 'x?.call()'.
    // port: OptimizeCalls.ReferenceMap#isNormalOrOptChainCallOrNewTarget
    pub fn is_normal_or_opt_chain_call_or_new_target(
        compiler: &AbstractCompiler,
        n: NodeId,
    ) -> bool {
        Self::is_normal_or_opt_chain_call_or_new_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of
    /// [`Self::is_normal_or_opt_chain_call_or_new_target`].
    #[inline]
    pub(crate) fn is_normal_or_opt_chain_call_or_new_target_ast(ast: &Ast, n: NodeId) -> bool {
        Self::call_target_info_ast(ast, n).is_some()
    }

    /// Rust-only (performance divergence): single-dispatch equivalent of
    /// `is_normal_or_opt_chain_call_or_new_target_ast` returning `(call_or_new_node, is_dot_call)`
    /// where `is_dot_call` is true iff `n` is the receiver of a `.call(...)` / `?.call(...)`
    /// invocation.
    #[inline]
    pub(crate) fn call_target_info_ast(ast: &Ast, n: NodeId) -> Option<(NodeId, bool)> {
        let parent = n.get_parent(ast).unwrap();
        match parent.get_token(ast) {
            Token::CALL | Token::NEW | Token::OPTCHAIN_CALL => {
                (parent.get_first_child(ast) == Some(n)).then_some((parent, false))
            }
            Token::GETPROP => {
                let gp = parent.get_parent(ast);
                let gp_node = gp.unwrap();
                (gp_node.is_call(ast)
                    && parent.is_first_child_of(ast, gp)
                    && parent.get_string_ref(ast) == "call")
                    .then_some((gp_node, true))
            }
            Token::OPTCHAIN_GETPROP => {
                let gp = parent.get_parent(ast);
                let gp_node = gp.unwrap();
                (gp_node.is_opt_chain_call(ast)
                    && parent.is_first_child_of(ast, gp)
                    && parent.get_string_ref(ast) == "call")
                    .then_some((gp_node, true))
            }
            _ => None,
        }
    }

    /// Whether the provided node acts as the target function in a call expression including
    /// .call expressions. For example, returns true for 'x' in 'x.call()'.
    // port: OptimizeCalls.ReferenceMap#isCallTarget
    pub fn is_call_target(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_call_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of [`Self::is_call_target`].
    #[inline]
    pub(crate) fn is_call_target_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        if parent.is_call(ast) && n.is_first_child_of(ast, Some(parent)) {
            return true;
        }

        // Java dereferences grandParent only once parent.isGetProp() holds: a detached
        // parent (no grandparent) answers false.
        let grand_parent = parent.get_parent(ast);
        parent.is_get_prop(ast)
            && grand_parent.unwrap().is_call(ast)
            && parent.is_first_child_of(ast, grand_parent)
            && parent.get_string_ref(ast) == "call"
    }

    /// Whether the provided node acts as the target function in an optional chain call
    /// expression including .call expressions. For example, returns true for 'x' in 'x?.call()'.
    // port: OptimizeCalls.ReferenceMap#isOptChainCallTarget
    pub fn is_opt_chain_call_target(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_opt_chain_call_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of [`Self::is_opt_chain_call_target`].
    #[inline]
    pub(crate) fn is_opt_chain_call_target_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        if parent.is_opt_chain_call(ast) && n.is_first_child_of(ast, Some(parent)) {
            return true;
        }

        // As isCallTarget: grandParent is dereferenced only after parent.isOptChainGetProp().
        let grand_parent = parent.get_parent(ast);
        parent.is_opt_chain_get_prop(ast)
            && grand_parent.unwrap().is_opt_chain_call(ast)
            && parent.is_first_child_of(ast, grand_parent)
            && parent.get_string_ref(ast) == "call"
    }

    /// Whether the provided node acts as the target function in a new expression.
    // port: OptimizeCalls.ReferenceMap#isNewTarget
    pub fn is_new_target(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_new_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of [`Self::is_new_target`].
    #[inline]
    pub(crate) fn is_new_target_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        parent.is_new(ast) && parent.get_first_child(ast) == Some(n)
    }

    /// Finds the associated call node for a node for which isNormalOrOptChainCallOrNewTarget
    /// returns true.
    // port: OptimizeCalls.ReferenceMap#getCallOrNewNodeForTarget
    pub fn get_call_or_new_node_for_target(compiler: &AbstractCompiler, n: NodeId) -> NodeId {
        Self::get_call_or_new_node_for_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of
    /// [`Self::get_call_or_new_node_for_target`].
    pub(crate) fn get_call_or_new_node_for_target_ast(ast: &Ast, n: NodeId) -> NodeId {
        let mut maybe_call = n.get_parent(ast).unwrap();
        check_state!(
            n.is_first_child_of(ast, Some(maybe_call)),
            "%s\n\n%s",
            maybe_call.to_string(ast),
            n.to_string(ast)
        );

        if NodeUtil::is_call_or_new(ast, maybe_call) {
            // e.g. `n` input param is the `a` in `a()` or `a?.()`
            maybe_call
        } else {
            // e.g. `n` input param is the `a` in `a.b()` or `a?.b()`.
            let child = maybe_call;
            maybe_call = child.get_parent(ast).unwrap();

            check_state!(
                NodeUtil::is_normal_or_opt_chain_get_prop(ast, child),
                "%s",
                child.to_string(ast)
            );
            check_state!(
                NodeUtil::is_normal_or_opt_chain_call(ast, maybe_call),
                "%s",
                maybe_call.to_string(ast)
            );
            check_state!(
                child.is_first_child_of(ast, Some(maybe_call)),
                "%s\n\n%s",
                maybe_call.to_string(ast),
                child.to_string(ast)
            );

            maybe_call
        }
    }

    /// Finds the call argument node matching the first parameter of the called function for a
    /// node for which isNormalOrOptChainCallOrNewTarget returns true. Specifically, corrects for
    /// the additional argument provided to .call expressions.
    // port: OptimizeCalls.ReferenceMap#getFirstArgumentForCallOrNewOrDotCall
    pub fn get_first_argument_for_call_or_new_or_dot_call(
        compiler: &AbstractCompiler,
        n: NodeId,
    ) -> Option<NodeId> {
        Self::get_argument_for_call_or_new_or_dot_call_ast(compiler, n, 0)
    }

    /// Rust-only (performance divergence): `&Ast` variant of
    /// [`Self::get_first_argument_for_call_or_new_or_dot_call`].
    #[inline]
    pub(crate) fn get_first_argument_for_call_or_new_or_dot_call_ast(
        ast: &Ast,
        n: NodeId,
    ) -> Option<NodeId> {
        Self::get_argument_for_call_or_new_or_dot_call_ast(ast, n, 0)
    }

    /// Finds the call argument node matching the parameter at the specified index of the called
    /// function for a node for which isNormalOrOptChainCallOrNewTarget returns true.
    /// Specifically, corrects for the additional argument provided to .call expressions.
    // port: OptimizeCalls.ReferenceMap#getArgumentForCallOrNewOrDotCall
    pub fn get_argument_for_call_or_new_or_dot_call(
        compiler: &AbstractCompiler,
        n: NodeId,
        index: i32,
    ) -> Option<NodeId> {
        Self::get_argument_for_call_or_new_or_dot_call_ast(compiler, n, index)
    }

    /// Rust-only (performance divergence): `&Ast` variant of
    /// [`Self::get_argument_for_call_or_new_or_dot_call`].
    pub(crate) fn get_argument_for_call_or_new_or_dot_call_ast(
        ast: &Ast,
        n: NodeId,
        index: i32,
    ) -> Option<NodeId> {
        let mut adjusted_index = index;
        let mut parent = n.get_parent(ast).unwrap();
        if !(parent.is_call(ast) || parent.is_opt_chain_call(ast) || parent.is_new(ast)) {
            parent = parent.get_parent(ast).unwrap();
            if NodeUtil::is_function_object_call(ast, parent) {
                adjusted_index += 1;
            }
        }
        NodeUtil::get_argument_for_call_or_new(ast, parent, adjusted_index)
    }

    // port: OptimizeCalls.ReferenceMap#isSimpleAssignmentTarget
    pub fn is_simple_assignment_target(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_simple_assignment_target_ast(compiler, n)
    }

    /// Rust-only (performance divergence): `&Ast` variant of
    /// [`Self::is_simple_assignment_target`].
    #[inline]
    pub(crate) fn is_simple_assignment_target_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        // `ref = value;`
        parent.is_assign(ast)
            && n.is_first_child_of(ast, Some(parent))
            && parent.get_parent(ast).unwrap().is_expr_result(ast)
    }
}

enum SmallRefList {
    One(NodeId),
    Many(Vec<NodeId>),
}

impl SmallRefList {
    #[inline]
    fn push(&mut self, n: NodeId) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, n]),
            Self::Many(v) => v.push(n),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }
}

/// Rust-only (performance divergence): exact dense bitset indexed by `JsString::interned_pool_id`
/// (with a `has_non_interned` escape hatch when any element is a non-interned `Shared` string).
/// Resolves both true positives AND true negatives for interned identifiers in a single bit test
/// with zero hashing or hash-table probing.
#[derive(Default)]
struct PoolBitSet {
    bits: Vec<u64>,
    has_non_interned: bool,
}

impl PoolBitSet {
    fn clear(&mut self) {
        self.bits.clear();
        self.has_non_interned = false;
    }

    #[inline]
    fn insert(&mut self, s: &JsString) {
        if let Some(pid) = s.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if word >= self.bits.len() {
                self.bits.resize(word + 1, 0);
            }
            self.bits[word] |= 1u64 << (pid & 63);
        } else {
            self.has_non_interned = true;
        }
    }

    /// Returns `Some(true)` if `pid` is definitely in the set, `Some(false)` if definitely absent,
    /// or `None` if a fallback string probe is needed (`has_non_interned == true`).
    #[inline]
    fn contains_interned(&self, pid: u32) -> Option<bool> {
        let word = (pid >> 6) as usize;
        if let Some(&w) = self.bits.get(word)
            && (w & (1u64 << (pid & 63))) != 0
        {
            return Some(true);
        }
        if !self.has_non_interned {
            Some(false)
        } else {
            None
        }
    }
}

/// Rust-only (performance divergence): persistent string-to-`u32` symbol table stored inside
/// `UnitReferenceCache` so cached units store compact `(u32, u32, u32)` entries and merging uses
/// dense `u32` IDs with zero `JsString` cloning or hashing.
#[derive(Default)]
struct SymbolUniverse {
    strings: Vec<JsString>,
    to_id: LookupMap<JsString, u32>,
    pool_to_id: LookupMap<u32, u32>,
    has_non_interned: bool,
}

impl SymbolUniverse {
    #[inline]
    fn len(&self) -> usize {
        self.strings.len()
    }

    #[inline]
    fn get_id(&self, s: &JsString) -> Option<u32> {
        if let Some(pid) = s.interned_pool_id() {
            if let Some(&id) = self.pool_to_id.get(&pid) {
                return Some(id);
            }
            if !self.has_non_interned {
                return None;
            }
        }
        self.to_id.get(s).copied()
    }

    #[inline]
    fn get_id_by_pool_id(&self, pid: u32) -> Option<u32> {
        self.pool_to_id.get(&pid).copied()
    }

    #[inline]
    fn intern_owned(&mut self, s: JsString) -> u32 {
        let pid = s.interned_pool_id();
        if let Some(pid) = pid
            && let Some(&id) = self.pool_to_id.get(&pid)
        {
            return id;
        }
        if let Some(&id) = self.to_id.get(&s) {
            if let Some(pid) = pid {
                self.pool_to_id.insert(pid, id);
            }
            return id;
        }
        let id = self.strings.len() as u32;
        if let Some(pid) = pid {
            self.pool_to_id.insert(pid, id);
        } else {
            self.has_non_interned = true;
        }
        self.strings.push(s.clone());
        self.to_id.insert(s, id);
        id
    }

    #[inline]
    fn get_str(&self, id: u32) -> &JsString {
        &self.strings[id as usize]
    }
}

/// High bit tagging a worker-local symbol ID not yet interned into the shared `SymbolUniverse`.
const LOCAL_SYM_BIT: u32 = 1 << 31;

/// Rust-only (performance divergence): per-worker scratch recorder grouping each unit's references
/// in exact first-seen order keyed by `JsString::interned_pool_id()` (`u32`, zero UTF-16 hashing
/// or equality comparisons on the hot path, with a `&JsString` fallback for rare non-interned
/// strings), then resolving each unique spelling ONCE per unit into persistent `u32` IDs.
struct SymRecorder<'a, 'u> {
    shared: &'u SymbolUniverse,
    local_strings: Vec<JsString>,
    local_to_id: LookupMap<JsString, u32>,
    local_pool_to_id: LookupMap<u32, u32>,
    local_has_non_interned: bool,
    unit_pos_pool: LookupMap<u32, u32>,
    unit_pos_other: LookupMap<&'a JsString, u32>,
    unit_keys: Vec<(Option<u32>, &'a JsString, SmallRefList)>,
}

impl<'a, 'u> SymRecorder<'a, 'u> {
    fn new(shared: &'u SymbolUniverse) -> Self {
        Self {
            shared,
            local_strings: Vec::new(),
            local_to_id: LookupMap::default(),
            local_pool_to_id: LookupMap::default(),
            local_has_non_interned: false,
            unit_pos_pool: LookupMap::with_capacity(64),
            unit_pos_other: LookupMap::default(),
            unit_keys: Vec::with_capacity(64),
        }
    }

    fn start_unit(&mut self, key_cap: usize) {
        self.unit_keys.clear();
        self.unit_pos_pool.clear();
        if !self.unit_pos_other.is_empty() {
            self.unit_pos_other.clear();
        }
        if self.unit_keys.capacity() < key_cap {
            self.unit_keys.reserve(key_cap - self.unit_keys.len());
        }
        if self.unit_pos_pool.capacity() < key_cap {
            self.unit_pos_pool.reserve(key_cap);
        }
    }

    #[inline]
    fn record(&mut self, name: &'a JsString, node: NodeId) {
        if let Some(pid) = name.interned_pool_id() {
            // Only a new spelling gets the next slot. A non-interned copy
            // may already have claimed a slot earlier in this unit.
            let next = self.unit_keys.len() as u32;
            let pos = *self.unit_pos_pool.entry(pid).or_insert_with(|| {
                if self.unit_pos_other.is_empty() {
                    next
                } else {
                    self.unit_pos_other.get(name).copied().unwrap_or(next)
                }
            });
            if pos == next {
                self.unit_keys
                    .push((Some(pid), name, SmallRefList::One(node)));
            } else {
                self.unit_keys[pos as usize].2.push(node);
            }
            return;
        }
        if let Some(&pos) = self.unit_pos_other.get(name) {
            self.unit_keys[pos as usize].2.push(node);
        } else {
            // Check if an interned copy with the same spelling is already in `unit_keys`.
            if !self.unit_pos_pool.is_empty()
                && let Some((pos, _)) = self
                    .unit_keys
                    .iter()
                    .enumerate()
                    .find(|(_, (_, s, _))| *s == name)
            {
                let pos = pos as u32;
                self.unit_pos_other.insert(name, pos);
                self.unit_keys[pos as usize].2.push(node);
                return;
            }
            let pos = self.unit_keys.len() as u32;
            self.unit_pos_other.insert(name, pos);
            self.unit_keys.push((None, name, SmallRefList::One(node)));
        }
    }

    fn finish_unit(&mut self) -> GroupedSymRefs {
        if self.unit_keys.is_empty() {
            return GroupedSymRefs::default();
        }
        let total_nodes: usize = self.unit_keys.iter().map(|(_, _, v)| v.len()).sum();
        let mut keys = Vec::with_capacity(self.unit_keys.len());
        let mut nodes = Vec::with_capacity(total_nodes);
        let shared_nonempty = !self.shared.strings.is_empty();
        for (opt_pid, name, v) in self.unit_keys.drain(..) {
            let shared_id = if shared_nonempty {
                if let Some(pid) = opt_pid {
                    if let Some(id) = self.shared.get_id_by_pool_id(pid) {
                        Some(id)
                    } else if self.shared.has_non_interned {
                        self.shared.to_id.get(name).copied()
                    } else {
                        None
                    }
                } else {
                    self.shared.to_id.get(name).copied()
                }
            } else {
                None
            };
            let tagged_id = if let Some(id) = shared_id {
                id
            } else if !self.local_strings.is_empty()
                && let Some(local_id) = if let Some(pid) = opt_pid {
                    if let Some(&lid) = self.local_pool_to_id.get(&pid) {
                        Some(lid)
                    } else if self.local_has_non_interned {
                        self.local_to_id.get(name).copied()
                    } else {
                        None
                    }
                } else {
                    self.local_to_id.get(name).copied()
                }
            {
                LOCAL_SYM_BIT | local_id
            } else {
                let local_id = self.local_strings.len() as u32;
                if let Some(pid) = opt_pid {
                    self.local_pool_to_id.insert(pid, local_id);
                } else {
                    self.local_has_non_interned = true;
                }
                self.local_strings.push(name.clone());
                self.local_to_id.insert(name.clone(), local_id);
                LOCAL_SYM_BIT | local_id
            };
            let start = nodes.len() as u32;
            match v {
                SmallRefList::One(n) => nodes.push(n),
                SmallRefList::Many(v) => nodes.extend_from_slice(&v),
            }
            let end = nodes.len() as u32;
            keys.push((tagged_id, start, end));
        }
        let mut sym_bloom = [0u64; 4];
        for &(id, _, _) in &keys {
            if (id & LOCAL_SYM_BIT) == 0 {
                sym_bloom[((id >> 6) & 3) as usize] |= 1u64 << (id & 63);
            }
        }
        GroupedSymRefs {
            keys: keys.into_boxed_slice(),
            nodes: nodes.into_boxed_slice(),
            sym_bloom,
        }
    }
}

/// Rust-only (performance divergence): 2-hash 256-bit Bloom hash over a `JsString`, used to
/// summarize untracked `NAME`s in each cached `OptimizeCalls` unit so unchanged units are skipped
/// across `tracked_global_gen` bumps whenever no newly added global matches.
#[inline]
fn untracked_bloom_hashes(s: &JsString) -> (usize, u64, usize, u64) {
    let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    let h2 = h1.rotate_right(17).wrapping_mul(0x85eb_ca6b);
    (
        ((h1 >> 30) & 3) as usize,
        1u64 << ((h1 >> 24) & 63),
        ((h2 >> 30) & 3) as usize,
        1u64 << ((h2 >> 24) & 63),
    )
}

#[derive(Default)]
struct UntrackedNameTracker {
    bloom: [u64; 4],
    max_pid: u32,
    has_non_interned: bool,
}

impl UntrackedNameTracker {
    #[inline]
    fn clear(&mut self) {
        self.bloom = [0; 4];
        self.max_pid = 0;
        self.has_non_interned = false;
    }

    #[inline]
    fn record(&mut self, s: &JsString) {
        if let Some(pid) = s.interned_pool_id() {
            if pid > self.max_pid {
                self.max_pid = pid;
            }
        } else {
            self.has_non_interned = true;
        }
        let (w1, m1, w2, m2) = untracked_bloom_hashes(s);
        self.bloom[w1] |= m1;
        self.bloom[w2] |= m2;
    }
}

/// Rust-only (performance divergence): 2-hash 32K-bit L1-resident Bloom filter (4 KB) used to
/// reject non-global local variable `NAME`s in ~2 cycles with <5% false positives even with
/// thousands of global names.
const BLOOM32K_WORDS: usize = 512;

#[inline]
fn bloom32k_hashes(s: &JsString) -> (usize, u64, usize, u64) {
    let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    let h2 = h1.rotate_right(17).wrapping_mul(0x85eb_ca6b);
    (
        ((h1 >> 23) & 511) as usize,
        1u64 << ((h1 >> 17) & 63),
        ((h2 >> 23) & 511) as usize,
        1u64 << ((h2 >> 17) & 63),
    )
}

#[inline]
fn bloom32k_insert(bloom: &mut [u64; BLOOM32K_WORDS], s: &JsString) {
    let (w1, b1, w2, b2) = bloom32k_hashes(s);
    bloom[w1] |= b1;
    bloom[w2] |= b2;
}

#[inline]
fn bloom32k_contains(bloom: &[u64; BLOOM32K_WORDS], s: &JsString) -> bool {
    let (w1, b1, w2, b2) = bloom32k_hashes(s);
    (bloom[w1] & b1) != 0 && (bloom[w2] & b2) != 0
}

/// Rust-only (performance divergence): 2-hash 64K-bit L1-resident Bloom filter (8 KB) used to
/// skip probing the ~15K-entry `extern_props` table for non-extern property accesses.
const BLOOM64K_WORDS: usize = 1024;

#[inline]
fn bloom64k_hashes(s: &JsString) -> (usize, u64, usize, u64) {
    let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    let h2 = h1.rotate_right(17).wrapping_mul(0x85eb_ca6b);
    (
        ((h1 >> 22) & 1023) as usize,
        1u64 << ((h1 >> 16) & 63),
        ((h2 >> 22) & 1023) as usize,
        1u64 << ((h2 >> 16) & 63),
    )
}

#[inline]
fn bloom64k_insert(bloom: &mut [u64; BLOOM64K_WORDS], s: &JsString) {
    let (w1, b1, w2, b2) = bloom64k_hashes(s);
    bloom[w1] |= b1;
    bloom[w2] |= b2;
}

#[inline]
fn bloom64k_contains(bloom: &[u64; BLOOM64K_WORDS], s: &JsString) -> bool {
    let (w1, b1, w2, b2) = bloom64k_hashes(s);
    (bloom[w1] & b1) != 0 && (bloom[w2] & b2) != 0
}

/// Rust-only (performance divergence): per-worker scratch recorder for pre-interned `u32` symbol
/// IDs (global names in `UnitReferenceCache`), grouping references per unit with integer keys and
/// zero string cloning or post-walk remapping.
struct IdSymRecorder {
    unit_pos: LookupMap<u32, u32>,
    unit_keys: Vec<(u32, SmallRefList)>,
}

impl IdSymRecorder {
    fn new() -> Self {
        Self {
            unit_pos: LookupMap::with_capacity(64),
            unit_keys: Vec::with_capacity(64),
        }
    }

    fn start_unit(&mut self, key_cap: usize) {
        self.unit_keys.clear();
        self.unit_pos.clear();
        if self.unit_keys.capacity() < key_cap {
            self.unit_keys.reserve(key_cap - self.unit_keys.len());
        }
        if self.unit_pos.capacity() < key_cap {
            self.unit_pos.reserve(key_cap);
        }
    }

    #[inline]
    fn record(&mut self, sym_id: u32, node: NodeId) {
        let next = self.unit_keys.len() as u32;
        let pos = *self.unit_pos.entry(sym_id).or_insert(next);
        if pos == next {
            self.unit_keys.push((sym_id, SmallRefList::One(node)));
        } else {
            self.unit_keys[pos as usize].1.push(node);
        }
    }

    fn finish_unit(&mut self) -> GroupedSymRefs {
        if self.unit_keys.is_empty() {
            return GroupedSymRefs::default();
        }
        let total_nodes: usize = self.unit_keys.iter().map(|(_, v)| v.len()).sum();
        let mut keys = Vec::with_capacity(self.unit_keys.len());
        let mut nodes = Vec::with_capacity(total_nodes);
        let mut sym_bloom = [0u64; 4];
        for (sym_id, v) in self.unit_keys.drain(..) {
            sym_bloom[((sym_id >> 6) & 3) as usize] |= 1u64 << (sym_id & 63);
            let start = nodes.len() as u32;
            match v {
                SmallRefList::One(n) => nodes.push(n),
                SmallRefList::Many(v) => nodes.extend_from_slice(&v),
            }
            let end = nodes.len() as u32;
            keys.push((sym_id, start, end));
        }
        GroupedSymRefs {
            keys: keys.into_boxed_slice(),
            nodes: nodes.into_boxed_slice(),
            sym_bloom,
        }
    }
}

/// Rust-only (performance divergence): direct read-only `&Ast` walker for
/// `ReferenceMapBuildingCallback`. Only builds `global_scope` (reusing `SyntacticScopeCache`,
/// avoiding creating local scopes across the whole AST) and fans out independent script chunks
/// across worker threads on large multi-script inputs while merging in exact AST order.
struct ReferenceMapBuilder<'a, 'b, 'u> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    extern_props: &'a IndexSet<JsString>,
    extern_props_bloom: Option<&'a [u64; BLOOM64K_WORDS]>,
    extern_props_pool: Option<&'a PoolBitSet>,
    global_names: Option<&'a LookupSet<JsString>>,
    name_universe: Option<&'a SymbolUniverse>,
    global_name_bloom: &'a [u64; BLOOM32K_WORDS],
    global_name_pool: Option<&'a PoolBitSet>,
    consider_externs: bool,
    current_script: Option<NodeId>,
    current_node: Option<NodeId>,
    names: IndexMap<JsString, Vec<NodeId>>,
    props: IndexMap<JsString, Vec<NodeId>>,
    /// Rust-only (performance divergence): when set, the references of the walked unit are
    /// recorded here using persistent `u32` symbol IDs (`UnitReferenceCache`).
    rec_names: Option<&'b mut IdSymRecorder>,
    rec_props: Option<&'b mut SymRecorder<'a, 'u>>,
    /// Rust-only (performance divergence): summarizes untracked `NAME`s in cached units so
    /// `tracked_global_gen` bumps do not invalidate unrelated unchanged units.
    untracked_names: Option<&'b mut UntrackedNameTracker>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_OPTIMIZE_CALLS_CACHE=off` walks every top-level statement in every run;
/// `=verify` walks them all and compares the cached references with the walk.
static UNIT_CACHE_MODE: std::sync::LazyLock<UnitCacheMode> = std::sync::LazyLock::new(|| {
    match std::env::var("CLOSURE_RS_OPTIMIZE_CALLS_CACHE").as_deref() {
        Ok("off") => UnitCacheMode::Off,
        Ok("verify") => UnitCacheMode::Verify,
        _ => UnitCacheMode::On,
    }
});

/// Rust-only (performance divergence): references grouped by persistent `u32` symbol ID in exact
/// first-seen order within a unit, stored as two flat boxed slices (`keys` + `nodes`) plus a
/// 256-bit symbol-ID Bloom mask for skipping non-matching units during incremental merges.
#[derive(Default, PartialEq)]
struct GroupedSymRefs {
    keys: Box<[(u32, u32, u32)]>,
    nodes: Box<[NodeId]>,
    sym_bloom: [u64; 4],
}

impl GroupedSymRefs {
    fn remap_local(&mut self, remap: &[u32]) {
        if remap.is_empty() {
            return;
        }
        for (id, _, _) in &mut self.keys {
            if (*id & LOCAL_SYM_BIT) != 0 {
                let mapped = remap[(*id & !LOCAL_SYM_BIT) as usize];
                *id = mapped;
                self.sym_bloom[((mapped >> 6) & 3) as usize] |= 1u64 << (mapped & 63);
            }
        }
    }
}

const SUB_IIFE_SPLIT_CHARS: usize = 16_000;
const SUB_IIFE_CHUNK_CHARS: usize = 24_000;
const SUB_IIFE_CHUNK_STMTS: usize = 48;

/// Rust-only (performance divergence): a unit of AST nodes walked together in `OptimizeCalls`
/// (a chunk of consecutive top-level script statements, a body-statement chunk of a split giant
/// top-level IIFE / UMD factory, a `visit_only` wrapper node, or a whole script/root).
#[derive(Clone)]
struct OptCallUnit {
    script: Option<NodeId>,
    parent: Option<NodeId>,
    nodes: Arc<[NodeId]>,
    /// Precomputed source length sum of `nodes` so parallel schedulers avoid re-reading `ast.cold`.
    chars: usize,
    /// When true, only `visit(n, token)` is called on each node without recursing into children
    /// (used for `GETPROP(fn, "call"|"apply")` and `VAR/LET/CONST` `NAME` wrappers of split IIFEs).
    visit_only: bool,
}

fn is_splittable_iife_function(ast: &Ast, f: NodeId) -> bool {
    if (f.get_length(ast).max(0) as usize) < SUB_IIFE_SPLIT_CHARS {
        return false;
    }
    let Some(body) = f.get_last_child(ast) else {
        return false;
    };
    if !body.is_block(ast) || body.is_synthetic_block(ast) {
        return false;
    }
    body.get_first_child(ast)
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))
        .is_some()
}

fn push_split_iife_function(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    script: NodeId,
    f: NodeId,
    units: &mut Vec<OptCallUnit>,
    depth: u8,
) {
    let fn_name = f.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    let body = params.get_next(ast).unwrap();
    units.push(OptCallUnit {
        script: Some(script),
        parent: Some(f),
        nodes: Arc::from([fn_name, params]),
        chars: (fn_name.get_length(ast).max(0) + params.get_length(ast).max(0)) as usize,
        visit_only: false,
    });
    let mut chunk: Vec<NodeId> = Vec::new();
    let mut chunk_chars = 0usize;
    let flush_chunk = |units: &mut Vec<OptCallUnit>, chunk: &mut Vec<NodeId>, chars: &mut usize| {
        if !chunk.is_empty() {
            units.push(OptCallUnit {
                script: Some(script),
                parent: Some(body),
                nodes: Arc::from(std::mem::take(chunk)),
                chars: *chars,
                visit_only: false,
            });
            *chars = 0;
        }
    };
    let mut st = body.get_first_child(ast);
    while let Some(stmt) = st {
        let len = stmt.get_length(ast).max(0) as usize;
        if depth < 2 && len >= SUB_IIFE_SPLIT_CHARS {
            let before_len = units.len();
            if try_push_split_top_level_iife(ast, coding_convention, script, stmt, units, depth + 1)
            {
                if !chunk.is_empty() {
                    let split_tail = units.split_off(before_len);
                    flush_chunk(units, &mut chunk, &mut chunk_chars);
                    units.extend(split_tail);
                }
                st = stmt.get_next(ast);
                continue;
            }
        }
        if !chunk.is_empty()
            && (chunk.len() >= SUB_IIFE_CHUNK_STMTS || chunk_chars + len >= SUB_IIFE_CHUNK_CHARS)
        {
            flush_chunk(units, &mut chunk, &mut chunk_chars);
        }
        chunk.push(stmt);
        chunk_chars += len;
        if chunk_chars >= SUB_IIFE_CHUNK_CHARS {
            flush_chunk(units, &mut chunk, &mut chunk_chars);
        }
        st = stmt.get_next(ast);
    }
    flush_chunk(units, &mut chunk, &mut chunk_chars);
}

fn try_push_split_top_level_iife(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    script: NodeId,
    stmt: NodeId,
    units: &mut Vec<OptCallUnit>,
    depth: u8,
) -> bool {
    let (mut cur, decl_name) = match stmt.get_token(ast) {
        Token::EXPR_RESULT => {
            let Some(expr) = stmt.get_first_child(ast) else {
                return false;
            };
            (expr, None)
        }
        Token::VAR | Token::LET | Token::CONST => {
            let Some(name) = stmt.get_first_child(ast) else {
                return false;
            };
            if name.get_next(ast).is_some() || !name.is_name(ast) {
                return false;
            }
            let Some(init) = name.get_first_child(ast) else {
                return false;
            };
            (init, Some(name))
        }
        _ => return false,
    };
    let mut assign_lhs: Option<(NodeId, NodeId)> = None;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                let Some(child) = cur.get_first_child(ast) else {
                    return false;
                };
                cur = child;
            }
            Token::ASSIGN if assign_lhs.is_none() => {
                let Some(lhs) = cur.get_first_child(ast) else {
                    return false;
                };
                let Some(rhs) = cur.get_last_child(ast) else {
                    return false;
                };
                assign_lhs = Some((cur, lhs));
                cur = rhs;
            }
            Token::CALL | Token::OPTCHAIN_CALL => break,
            _ => return false,
        }
    }
    if !cur.is_call(ast) && !cur.is_opt_chain_call(ast) {
        return false;
    }
    let Some(callee) = cur.get_first_child(ast) else {
        return false;
    };
    // Keep property-rename calls intact so `visit(CALL)` sees them.
    if cur.is_call(ast) && coding_convention.is_property_rename_function(ast, callee) {
        return false;
    }
    // Check direct `FUNCTION` callee, `GETPROP(fn, "call"|"apply")` callee, or giant `FUNCTION`
    // arguments (e.g. UMD factories).
    let (callee_split_fn, callee_visit_prop) =
        if callee.is_function(ast) && is_splittable_iife_function(ast, callee) {
            (Some(callee), None)
        } else if (callee.is_get_prop(ast) || callee.is_opt_chain_get_prop(ast))
            && {
                let prop = callee.get_string_ref(ast);
                prop == "call" || prop == "apply"
            }
            && let Some(recv) = callee.get_first_child(ast)
            && recv.is_function(ast)
            && is_splittable_iife_function(ast, recv)
        {
            (Some(recv), Some(callee))
        } else {
            (None, None)
        };
    let mut any_split_arg = false;
    if callee_split_fn.is_none() {
        let mut arg = callee.get_next(ast);
        while let Some(a) = arg {
            if a.is_function(ast) && is_splittable_iife_function(ast, a) {
                any_split_arg = true;
                break;
            }
            arg = a.get_next(ast);
        }
    }
    if callee_split_fn.is_none() && !any_split_arg {
        return false;
    }
    if let Some((assign_node, lhs)) = assign_lhs {
        units.push(OptCallUnit {
            script: Some(script),
            parent: Some(assign_node),
            nodes: Arc::from([lhs]),
            chars: lhs.get_length(ast).max(0) as usize,
            visit_only: false,
        });
    }
    if let Some(fn_node) = callee_split_fn {
        push_split_iife_function(ast, coding_convention, script, fn_node, units, depth);
        if let Some(prop_node) = callee_visit_prop {
            units.push(OptCallUnit {
                script: Some(script),
                parent: Some(cur),
                nodes: Arc::from([prop_node]),
                chars: 1,
                visit_only: true,
            });
        }
    } else {
        units.push(OptCallUnit {
            script: Some(script),
            parent: Some(cur),
            nodes: Arc::from([callee]),
            chars: callee.get_length(ast).max(0) as usize,
            visit_only: false,
        });
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) && is_splittable_iife_function(ast, a) {
            push_split_iife_function(ast, coding_convention, script, a, units, depth);
        } else {
            units.push(OptCallUnit {
                script: Some(script),
                parent: Some(cur),
                nodes: Arc::from([a]),
                chars: a.get_length(ast).max(0) as usize,
                visit_only: false,
            });
        }
        arg = a.get_next(ast);
    }
    if let Some(name_node) = decl_name {
        units.push(OptCallUnit {
            script: Some(script),
            parent: Some(stmt),
            nodes: Arc::from([name_node]),
            chars: 1,
            visit_only: true,
        });
    }
    true
}

#[derive(PartialEq)]
struct UnitReferences {
    /// The unit's script argument of the walk.
    script: Option<NodeId>,
    /// The parent of the unit's root nodes when recorded.
    parent: Option<NodeId>,
    /// Whether this unit recorded only `visit(n)` without descending into children.
    visit_only: bool,
    /// Generation of `UnitReferenceCache::tracked_global_names` used to filter `names`.
    global_gen: u32,
    /// For multi-node chunks (`nodes.len() > 1`), `nodes[1..]` so insertions/removals/reorderings
    /// invalidate the chunk.
    extra_nodes: Option<Arc<[NodeId]>>,
    /// Deep structural change stamp per root node in `unit.nodes`
    /// (`recorded_deep_stamp(n)` checked via `structural_eq`). A structural change anywhere inside
    /// the unit (including any nested function) advances the deep stamp of its root node in O(1).
    stamps: Arc<[(NodeId, crate::syntactic_scope_cache::DeepFunctionStamp)]>,
    /// `maybe_add_name_reference(name_node, n)` filtered by `tracked_global_names` as of
    /// `global_gen`, grouped by persistent `name_universe` ID.
    names: GroupedSymRefs,
    /// `maybe_add_prop_reference` calls that passed the extern-property filter, grouped by
    /// persistent `prop_universe` ID. Shared via `Arc` so a names-only refresh reuses `props`
    /// with zero copying and preserves `Arc::ptr_eq` for incremental prop merging.
    props: Arc<GroupedSymRefs>,
    /// Every `is_quoted_string_key` read and its result (a property, not the structure).
    quoted: Arc<[(NodeId, bool)]>,
    /// Rust-only (performance divergence): 256-bit 2-hash Bloom filter + max `interned_pool_id()`
    /// of untracked `NAME`s in this unit, proving unaffected units are full hits across
    /// `tracked_global_gen` bumps without re-walking or breaking `Arc::ptr_eq`.
    untracked_bloom: [u64; 4],
    max_untracked_pid: u32,
    has_non_interned_untracked: bool,
}

struct AddedGlobalEntry {
    global_gen: u32,
    pool_id: Option<u32>,
    hashes: (usize, u64, usize, u64),
}

impl UnitReferences {
    /// Returns true if none of the global names added after `self.global_gen` can possibly appear
    /// among this unit's untracked `NAME`s.
    #[inline]
    fn unaffected_by_added_globals(&self, history: &[AddedGlobalEntry]) -> bool {
        if self.untracked_bloom == [0; 4] {
            return true;
        }
        for entry in history.iter().rev() {
            if entry.global_gen <= self.global_gen {
                break;
            }
            if !self.has_non_interned_untracked
                && let Some(pid) = entry.pool_id
                && pid > self.max_untracked_pid
            {
                continue;
            }
            let (w1, m1, w2, m2) = entry.hashes;
            if (self.untracked_bloom[w1] & m1) == 0 || (self.untracked_bloom[w2] & m2) == 0 {
                continue;
            }
            return false;
        }
        true
    }
}

/// Rust-only (performance divergence): merged `ReferenceMap` plus per-symbol `(sym_id, first_unit,
/// first_key)` metadata preserved from the previous `!consider_externs` run so Runs 2–4 reuse
/// untouched symbols with zero re-merging or `Vec<NodeId>` copying.
struct PrevMergedState {
    entries: Vec<Arc<UnitReferences>>,
    accessor_summary: Option<Arc<AccessorSummary>>,
    was_global_name: Vec<bool>,
    was_not_accessor_prop: Vec<bool>,
    name_meta: Vec<(u32, u32, u32)>,
    prop_meta: Vec<(u32, u32, u32)>,
    reference_map: ReferenceMap,
}

/// Metadata returned by `collect_with_unit_cache` to `OptimizeCalls::process` so the resulting
/// `ReferenceMap` can be stashed back into `UnitReferenceCache::prev_merged` if untouched by passes.
struct CollectedMeta {
    entries: Vec<Arc<UnitReferences>>,
    is_global_name: Vec<bool>,
    is_not_accessor_prop: Vec<bool>,
    name_meta: Vec<(u32, u32, u32)>,
    prop_meta: Vec<(u32, u32, u32)>,
}

/// Rust-only (performance divergence): persistent symbol interners, per-unit cached references,
/// and previous merged `ReferenceMap` state across `OptimizeCalls` runs that ignore externs.
pub(crate) struct UnitReferenceCache {
    /// The extern-property set the props were filtered with (None: none was set).
    extern_props: Option<Arc<IndexSet<JsString>>>,
    /// L1-resident 2-hash 64K-bit Bloom filter for `extern_props` (fallback for non-interned strings).
    extern_props_bloom: Box<[u64; BLOOM64K_WORDS]>,
    /// Exact `interned_pool_id` bitset for `extern_props`.
    extern_props_pool: PoolBitSet,
    /// L1-resident 2-hash 32K-bit Bloom filter for `name_universe` (monotonically growing superset
    /// of non-extern global names ever seen across runs).
    tracked_global_bloom: Box<[u64; BLOOM32K_WORDS]>,
    /// Exact `interned_pool_id` bitset for `name_universe`.
    tracked_global_pool: PoolBitSet,
    tracked_global_gen: u32,
    /// Incremental history of globals added after generation 1.
    added_globals_history: Vec<AddedGlobalEntry>,
    /// Persistent name string -> `u32` ID interner (contains exactly the tracked global names).
    name_universe: SymbolUniverse,
    /// Persistent prop string -> `u32` ID interner.
    prop_universe: SymbolUniverse,
    units: LookupMap<NodeId, Arc<UnitReferences>>,
    /// Per-script cached `OptCallUnit` decomposition keyed by structural `DeepFunctionStamp`.
    cached_script_units: LookupMap<NodeId, (DeepFunctionStamp, Arc<[OptCallUnit]>)>,
    /// Merged state from the last run, reused directly for symbols untouched by stale units.
    prev_merged: Option<PrevMergedState>,
}

impl Default for UnitReferenceCache {
    fn default() -> Self {
        Self {
            extern_props: None,
            extern_props_bloom: Box::new([0u64; BLOOM64K_WORDS]),
            extern_props_pool: PoolBitSet::default(),
            tracked_global_bloom: Box::new([0u64; BLOOM32K_WORDS]),
            tracked_global_pool: PoolBitSet::default(),
            tracked_global_gen: 0,
            added_globals_history: Vec::new(),
            name_universe: SymbolUniverse::default(),
            prop_universe: SymbolUniverse::default(),
            units: LookupMap::default(),
            cached_script_units: LookupMap::default(),
            prev_merged: None,
        }
    }
}

impl UnitReferences {
    /// Whether nothing the walk of the unit read has changed since.
    fn is_current(
        &self,
        ast: &Ast,
        scope_cache: &crate::syntactic_scope_cache::SyntacticScopeCache,
        script: Option<NodeId>,
        parent: Option<NodeId>,
        visit_only: bool,
        extra_nodes: &[NodeId],
    ) -> bool {
        if self.script != script
            || self.parent != parent
            || self.visit_only != visit_only
            || self.extra_nodes.as_deref().unwrap_or(&[]) != extra_nodes
        {
            return false;
        }
        self.stamps
            .iter()
            .all(|&(n, stamp)| scope_cache.recorded_deep_stamp(n).structural_eq(stamp))
            && self
                .quoted
                .iter()
                .all(|&(n, quoted)| n.is_quoted_string_key(ast) == quoted)
    }
}

#[inline]
fn unit_grouped(e: &UnitReferences, is_prop: bool) -> &GroupedSymRefs {
    if is_prop { &e.props } else { &e.names }
}

type SymPos = (u32, u32, u32);
type MergedSymbols = (IndexMap<JsString, Vec<NodeId>>, Vec<SymPos>);
type RadixStream = (Vec<SymPos>, Vec<Vec<NodeId>>, usize);
type UnitWalkResult = Result<(UnitReferences, bool), WalkFailure>;

/// Rust-only (performance divergence): single-thread or parallel radix merge of `entries` for one
/// symbol kind (`names` or `props`), preserving exact first-appearance key order and `Vec<NodeId>`
/// concatenation order.
fn full_merge_symbols(
    entries: &[Arc<UnitReferences>],
    universe: &SymbolUniverse,
    allowed: &[bool],
    is_prop: bool,
    merge_threads: usize,
) -> MergedSymbols {
    let sym_count = universe.len();
    if sym_count == 0 || entries.is_empty() {
        return (IndexMap::default(), Vec::new());
    }

    if merge_threads < 2 {
        let mut counts = vec![0u32; sym_count];
        let mut slot_of = vec![u32::MAX; sym_count];
        let mut meta: Vec<(u32, u32, u32)> = Vec::new();
        for (u_idx, entry) in entries.iter().enumerate() {
            let g = unit_grouped(entry, is_prop);
            for (k_idx, &(sym_id, st, en)) in g.keys.iter().enumerate() {
                let s = sym_id as usize;
                if !allowed[s] {
                    continue;
                }
                if counts[s] == 0 {
                    slot_of[s] = meta.len() as u32;
                    meta.push((sym_id, u_idx as u32, k_idx as u32));
                }
                counts[s] += en - st;
            }
        }
        let mut vecs: Vec<Vec<NodeId>> = meta
            .iter()
            .map(|&(sym_id, _, _)| Vec::with_capacity(counts[sym_id as usize] as usize))
            .collect();
        for entry in entries {
            let g = unit_grouped(entry, is_prop);
            let nodes = &g.nodes;
            for &(sym_id, st, en) in &g.keys {
                let slot = slot_of[sym_id as usize];
                if slot != u32::MAX {
                    vecs[slot as usize].extend_from_slice(&nodes[st as usize..en as usize]);
                }
            }
        }
        let mut map = IndexMap::with_capacity_and_hasher(meta.len(), Default::default());
        for (&(sym_id, _, _), v) in meta.iter().zip(vecs) {
            map.insert(universe.get_str(sym_id).clone(), v);
        }
        return (map, meta);
    }

    // Power-of-two radix partitioning: bucket `b` owns all `sym_id` with `(sym_id & mask) == b`.
    let num_buckets = merge_threads.next_power_of_two();
    let mask = (num_buckets - 1) as u32;
    let shift = num_buckets.trailing_zeros();
    let local_cap = (sym_count + num_buckets - 1) >> shift;
    let bucket_ids: Vec<u32> = (0..num_buckets as u32).collect();

    type RadixBucket = (Vec<(u32, u32, u32)>, Vec<Vec<NodeId>>);
    let mut buckets: Vec<Option<RadixBucket>> = (0..num_buckets).map(|_| None).collect();
    let batches = crate::parallel_parse::run_scoped_indexed(
        "closure-optcalls-radix",
        merge_threads,
        &bucket_ids,
        |_, &b| {
            let mut counts = vec![0u32; local_cap];
            let mut slot_of = vec![u32::MAX; local_cap];
            // `(u_idx, k_idx, sym_id)` already sorted by `(u_idx, k_idx)`.
            let mut first_order: Vec<(u32, u32, u32)> = Vec::new();
            for (u_idx, entry) in entries.iter().enumerate() {
                let g = unit_grouped(entry, is_prop);
                for (k_idx, &(sym_id, st, en)) in g.keys.iter().enumerate() {
                    if (sym_id & mask) != b {
                        continue;
                    }
                    if !allowed[sym_id as usize] {
                        continue;
                    }
                    let lid = (sym_id >> shift) as usize;
                    if counts[lid] == 0 {
                        slot_of[lid] = first_order.len() as u32;
                        first_order.push((u_idx as u32, k_idx as u32, sym_id));
                    }
                    counts[lid] += en - st;
                }
            }
            let mut vecs: Vec<Vec<NodeId>> = first_order
                .iter()
                .map(|&(_, _, sym_id)| {
                    Vec::with_capacity(counts[(sym_id >> shift) as usize] as usize)
                })
                .collect();
            for entry in entries {
                let g = unit_grouped(entry, is_prop);
                let nodes = &g.nodes;
                for &(sym_id, st, en) in &g.keys {
                    if (sym_id & mask) != b {
                        continue;
                    }
                    let slot = slot_of[(sym_id >> shift) as usize];
                    if slot != u32::MAX {
                        vecs[slot as usize].extend_from_slice(&nodes[st as usize..en as usize]);
                    }
                }
            }
            Some((first_order, vecs))
        },
    );
    for batch in batches {
        for (idx, bucket) in batch {
            buckets[idx] = Some(bucket);
        }
    }

    // K-way merge (`K <= 8`) of the sorted bucket streams into exact global first-appearance order.
    let mut streams: Vec<RadixStream> = buckets
        .into_iter()
        .map(|b| {
            let (order, vecs) = b.expect("every radix bucket processed");
            (order, vecs, 0usize)
        })
        .filter(|(order, _, _)| !order.is_empty())
        .collect();
    let total_active: usize = streams.iter().map(|(o, _, _)| o.len()).sum();
    let mut map = IndexMap::with_capacity_and_hasher(total_active, Default::default());
    let mut meta = Vec::with_capacity(total_active);
    for _ in 0..total_active {
        let mut best_stream = 0usize;
        let mut best_pos = (u32::MAX, u32::MAX);
        for (s_idx, (order, _, cur)) in streams.iter().enumerate() {
            if *cur < order.len() {
                let (u, k, _) = order[*cur];
                if (u, k) < best_pos {
                    best_pos = (u, k);
                    best_stream = s_idx;
                }
            }
        }
        let (order, vecs, cur) = &mut streams[best_stream];
        let (u, k, sym_id) = order[*cur];
        let v = std::mem::take(&mut vecs[*cur]);
        *cur += 1;
        meta.push((sym_id, u, k));
        map.insert(universe.get_str(sym_id).clone(), v);
    }
    (map, meta)
}

/// Rust-only (performance divergence): incremental update of a previously merged `(IndexMap, meta)`
/// reusing all untouched symbols' `Vec<NodeId>` directly and re-merging only dirty symbols.
#[allow(clippy::too_many_arguments)]
fn incremental_update_symbols(
    entries: &[Arc<UnitReferences>],
    universe: &SymbolUniverse,
    allowed: &[bool],
    dirty: &[bool],
    dirty_count: usize,
    old_to_new: &[u32],
    mut prev_map: IndexMap<JsString, Vec<NodeId>>,
    mut prev_meta: Vec<SymPos>,
    is_prop: bool,
    merge_threads: usize,
) -> MergedSymbols {
    if dirty_count == 0 {
        for &mut (_, ref mut u, _) in &mut prev_meta {
            *u = old_to_new[*u as usize];
        }
        return (prev_map, prev_meta);
    }

    // If too many symbols are dirty (> 50%), a full radix merge is faster than incremental merge.
    let sym_count = universe.len();
    if dirty_count * 2 >= prev_map.len().max(64) {
        drop(prev_map);
        drop(prev_meta);
        return full_merge_symbols(entries, universe, allowed, is_prop, merge_threads);
    }

    // Map active dirty symbols (`dirty && allowed`) to dense indices `0..active_dirty`.
    let mut dirty_slot = vec![u32::MAX; sym_count];
    let mut active_dirty_syms: Vec<u32> = Vec::with_capacity(dirty_count);
    for (s, (&is_d, &is_a)) in dirty.iter().zip(allowed.iter()).enumerate() {
        if is_d && is_a {
            dirty_slot[s] = active_dirty_syms.len() as u32;
            active_dirty_syms.push(s as u32);
        }
    }

    let active_dirty = active_dirty_syms.len();
    let mut counts = vec![0u32; active_dirty];
    let mut first_pos = vec![(u32::MAX, u32::MAX); active_dirty];
    let use_bloom = active_dirty <= 64;
    let mut dirty_bloom = [0u64; 4];
    if use_bloom {
        for &sym_id in &active_dirty_syms {
            dirty_bloom[((sym_id >> 6) & 3) as usize] |= 1u64 << (sym_id & 63);
        }
    }
    let mut dirty_vecs: Vec<Vec<NodeId>> = if active_dirty == 0 {
        Vec::new()
    } else if merge_threads >= 2 && entries.len() >= 128 && active_dirty >= 32 {
        // Rust-only (performance divergence): single-pass entry-sharded parallel incremental
        // merge. Each worker scans its contiguous slice of `entries` once, recording only the
        // dirty symbols it actually touches, and the main thread concatenates the <= 4 slices per
        // dirty symbol in exact unit order — eliminating the second full scan over all entries.
        let num_slices = merge_threads.min(entries.len() / 32).max(2);
        let chunk_len = entries.len().div_ceil(num_slices);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(num_slices);
        let mut s = 0usize;
        while s < entries.len() {
            let e = (s + chunk_len).min(entries.len());
            ranges.push((s, e));
            s = e;
        }
        type SliceHit = (u32, (u32, u32), Vec<NodeId>);
        let mut slice_outs: Vec<Vec<SliceHit>> = (0..ranges.len()).map(|_| Vec::new()).collect();
        let dirty_slot_ref = &dirty_slot;
        let batches = crate::parallel_parse::run_scoped_indexed(
            "closure-optcalls-inc",
            num_slices,
            &ranges,
            |_, &(start, end)| {
                let mut local_idx = vec![u32::MAX; active_dirty];
                let mut hits: Vec<SliceHit> = Vec::new();
                for (offset, entry) in entries[start..end].iter().enumerate() {
                    let g = unit_grouped(entry, is_prop);
                    if use_bloom
                        && ((g.sym_bloom[0] & dirty_bloom[0])
                            | (g.sym_bloom[1] & dirty_bloom[1])
                            | (g.sym_bloom[2] & dirty_bloom[2])
                            | (g.sym_bloom[3] & dirty_bloom[3]))
                            == 0
                    {
                        continue;
                    }
                    let u_idx = (start + offset) as u32;
                    let nodes = &g.nodes;
                    for (k_idx, &(sym_id, st, en)) in g.keys.iter().enumerate() {
                        let d_idx = dirty_slot_ref[sym_id as usize];
                        if d_idx == u32::MAX {
                            continue;
                        }
                        let di = d_idx as usize;
                        let slot = local_idx[di];
                        let slice = &nodes[st as usize..en as usize];
                        if slot == u32::MAX {
                            local_idx[di] = hits.len() as u32;
                            hits.push((d_idx, (u_idx, k_idx as u32), slice.to_vec()));
                        } else {
                            hits[slot as usize].2.extend_from_slice(slice);
                        }
                    }
                }
                Some(hits)
            },
        );
        for batch in batches {
            for (r_idx, hits) in batch {
                slice_outs[r_idx] = hits;
            }
        }
        let mut out_vecs: Vec<Vec<NodeId>> = (0..active_dirty).map(|_| Vec::new()).collect();
        for hits in slice_outs {
            for (d_idx, fp, v) in hits {
                let di = d_idx as usize;
                counts[di] += v.len() as u32;
                if out_vecs[di].is_empty() {
                    first_pos[di] = fp;
                    out_vecs[di] = v;
                } else {
                    out_vecs[di].extend_from_slice(&v);
                }
            }
        }
        out_vecs
    } else {
        // Single-pass serial incremental merge (eliminates Pass 2 over all entries).
        let mut out_vecs: Vec<Vec<NodeId>> = (0..active_dirty).map(|_| Vec::new()).collect();
        for (u_idx, entry) in entries.iter().enumerate() {
            let g = unit_grouped(entry, is_prop);
            if use_bloom
                && ((g.sym_bloom[0] & dirty_bloom[0])
                    | (g.sym_bloom[1] & dirty_bloom[1])
                    | (g.sym_bloom[2] & dirty_bloom[2])
                    | (g.sym_bloom[3] & dirty_bloom[3]))
                    == 0
            {
                continue;
            }
            let nodes = &g.nodes;
            for (k_idx, &(sym_id, st, en)) in g.keys.iter().enumerate() {
                let d_idx = dirty_slot[sym_id as usize];
                if d_idx == u32::MAX {
                    continue;
                }
                let di = d_idx as usize;
                if counts[di] == 0 {
                    first_pos[di] = (u_idx as u32, k_idx as u32);
                }
                let slice = &nodes[st as usize..en as usize];
                counts[di] += slice.len() as u32;
                out_vecs[di].extend_from_slice(slice);
            }
        }
        out_vecs
    };

    // Fast path: check if we can overwrite dirty entries directly in-place in `prev_map` with zero
    // `JsString` re-hashing (no new symbols added and exact key order preserved for all surviving
    // symbols; removed dirty symbols are compacted in-place via `IndexMap::retain`).
    let mut dirty_nonempty = 0usize;
    for &c in &counts {
        if c > 0 {
            dirty_nonempty += 1;
        }
    }
    let mut prev_dirty_seen = 0usize;
    let mut removed_count = 0usize;
    let mut can_in_place = true;
    let mut last_pos: Option<(u32, u32)> = None;
    for &(sym_id, old_u, old_k) in &prev_meta {
        let s = sym_id as usize;
        let new_pos = if dirty[s] {
            let d_idx = dirty_slot[s];
            if d_idx == u32::MAX || counts[d_idx as usize] == 0 {
                removed_count += 1;
                continue;
            }
            prev_dirty_seen += 1;
            first_pos[d_idx as usize]
        } else {
            (old_to_new[old_u as usize], old_k)
        };
        if let Some(lp) = last_pos
            && new_pos <= lp
        {
            can_in_place = false;
            break;
        }
        last_pos = Some(new_pos);
    }
    if can_in_place && prev_dirty_seen == dirty_nonempty {
        for (idx, &mut (sym_id, ref mut u, ref mut k)) in prev_meta.iter_mut().enumerate() {
            let s = sym_id as usize;
            if dirty[s] {
                let d_idx = dirty_slot[s];
                if d_idx == u32::MAX || counts[d_idx as usize] == 0 {
                    *u = u32::MAX;
                    prev_map.get_index_mut(idx).unwrap().1.clear();
                } else {
                    let di = d_idx as usize;
                    let (nu, nk) = first_pos[di];
                    *u = nu;
                    *k = nk;
                    *prev_map.get_index_mut(idx).unwrap().1 = std::mem::take(&mut dirty_vecs[di]);
                }
            } else {
                *u = old_to_new[*u as usize];
            }
        }
        if removed_count > 0 {
            prev_meta.retain(|&(_, u, _)| u != u32::MAX);
            prev_map.retain(|_, v| !v.is_empty());
        }
        return (prev_map, prev_meta);
    }

    // General incremental rebuild: move all untouched `(JsString, Vec<NodeId>)` entries directly
    // (zero `Vec<NodeId>` copying) and 2-way merge with the sorted non-empty dirty entries.
    let mut dirty_ordered: Vec<(u32, u32, u32, Vec<NodeId>)> = Vec::with_capacity(dirty_nonempty);
    for (di, (&sym_id, &c)) in active_dirty_syms.iter().zip(counts.iter()).enumerate() {
        if c > 0 {
            let (u, k) = first_pos[di];
            dirty_ordered.push((u, k, sym_id, std::mem::take(&mut dirty_vecs[di])));
        }
    }
    dirty_ordered.sort_unstable_by_key(|&(u, k, _, _)| (u, k));

    let est_len = prev_map.len().saturating_add(dirty_ordered.len());
    let mut new_map = IndexMap::with_capacity_and_hasher(est_len, Default::default());
    let mut new_meta = Vec::with_capacity(est_len);

    let mut clean_iter = prev_map
        .into_iter()
        .zip(prev_meta)
        .filter(|(_, (sym_id, _, _))| !dirty[*sym_id as usize])
        .map(|((k_str, v), (sym_id, old_u, old_k))| {
            (old_to_new[old_u as usize], old_k, sym_id, k_str, v)
        })
        .peekable();
    let mut dirty_iter = dirty_ordered.into_iter().peekable();

    loop {
        match (clean_iter.peek(), dirty_iter.peek()) {
            (Some(&(cu, ck, _, _, _)), Some(&(du, dk, _, _))) => {
                if (cu, ck) <= (du, dk) {
                    let (u, k, sym_id, k_str, v) = clean_iter.next().unwrap();
                    new_meta.push((sym_id, u, k));
                    new_map.insert(k_str, v);
                } else {
                    let (u, k, sym_id, v) = dirty_iter.next().unwrap();
                    new_meta.push((sym_id, u, k));
                    new_map.insert(universe.get_str(sym_id).clone(), v);
                }
            }
            (Some(_), None) => {
                for (u, k, sym_id, k_str, v) in clean_iter {
                    new_meta.push((sym_id, u, k));
                    new_map.insert(k_str, v);
                }
                break;
            }
            (None, Some(_)) => {
                for (u, k, sym_id, v) in dirty_iter {
                    new_meta.push((sym_id, u, k));
                    new_map.insert(universe.get_str(sym_id).clone(), v);
                }
                break;
            }
            (None, None) => break,
        }
    }

    (new_map, new_meta)
}

struct WalkFailure {
    script: Option<NodeId>,
    node: Option<NodeId>,
    payload: Box<dyn Any + Send>,
}

impl<'a> ReferenceMapBuilder<'a, '_, '_> {
    // port: OptimizeCalls.ReferenceMapBuildingCallback#ReferenceMapBuildingCallback
    // port: OptimizeCalls.ReferenceMapBuildingCallback#enterScope
    // port: OptimizeCalls.ReferenceMapBuildingCallback#exitScope
    fn collect(
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        consider_externs: bool,
        accessor_summary: &AccessorSummary,
        references: &mut ReferenceMap,
    ) -> (Option<CollectedMeta>, bool) {
        let scope_root = check_not_null!(externs.get_parent(compiler));
        check_state!(root.get_parent(compiler) == Some(scope_root));

        let global_scope = SyntacticScopeCreator::new().create_scope(compiler, scope_root, None);
        references.global_scope = Some(global_scope);

        let extern_props = check_not_null!(compiler.get_extern_property_set_js().cloned());

        let use_unit_cache = !consider_externs && *UNIT_CACHE_MODE != UnitCacheMode::Off;
        if use_unit_cache {
            SyntacticScopeCache::drain_changes(compiler);
        }

        // Collect ordered top-level units (scripts under `externs` and `root`, or chunked
        // top-level statements and split giant top-level IIFE / UMD factory bodies of each
        // non-module script) so multi-script, chunked and single-bundle compilations scan units in
        // parallel while keeping edits localized across runs and merging in exact AST order.
        let mut units: Vec<OptCallUnit> = Vec::new();
        let mut bundled = references.lacks_unused_externs.then(BundledReferences::new);
        {
            let mut cached_script_units = if use_unit_cache {
                std::mem::take(&mut compiler.optimize_calls_unit_cache.cached_script_units)
            } else {
                LookupMap::default()
            };
            let ast: &Ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            let coding_convention = compiler.get_coding_convention();
            for (is_externs, tree) in [(true, externs), (false, root)] {
                if tree.is_root(ast) {
                    let mut child = tree.get_first_child(ast);
                    while let Some(c) = child {
                        if !c.is_script(ast) || consider_externs || !c.is_from_externs(ast) {
                            if !is_externs
                                && c.is_script(ast)
                                && let Some(first) = c.get_first_child(ast)
                                && !first.is_module_body(ast)
                            {
                                let script_stamp =
                                    use_unit_cache.then(|| scope_cache.recorded_deep_stamp(c));
                                if let Some(stamp) = script_stamp
                                    && let Some((saved_stamp, cached)) = cached_script_units.get(&c)
                                    && saved_stamp.structural_eq(stamp)
                                {
                                    units.extend(cached.iter().cloned());
                                    child = c.get_next(ast);
                                    continue;
                                }
                                let script_start = units.len();
                                let mut chunk: Vec<NodeId> = Vec::new();
                                let mut chunk_chars = 0usize;
                                let flush_chunk =
                                    |units: &mut Vec<OptCallUnit>,
                                     chunk: &mut Vec<NodeId>,
                                     chunk_chars: &mut usize| {
                                        if !chunk.is_empty() {
                                            units.push(OptCallUnit {
                                                script: Some(c),
                                                parent: Some(c),
                                                nodes: Arc::from(std::mem::take(chunk)),
                                                chars: *chunk_chars,
                                                visit_only: false,
                                            });
                                            *chunk_chars = 0;
                                        }
                                    };
                                let mut st = Some(first);
                                while let Some(s) = st {
                                    let len = s.get_length(ast).max(0) as usize;
                                    let split_pushed = if len >= SUB_IIFE_SPLIT_CHARS {
                                        let before_len = units.len();
                                        if try_push_split_top_level_iife(
                                            ast,
                                            coding_convention,
                                            c,
                                            s,
                                            &mut units,
                                            0,
                                        ) {
                                            if !chunk.is_empty() {
                                                let split_tail = units.split_off(before_len);
                                                flush_chunk(
                                                    &mut units,
                                                    &mut chunk,
                                                    &mut chunk_chars,
                                                );
                                                units.extend(split_tail);
                                            }
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    if !split_pushed {
                                        if !chunk.is_empty()
                                            && (chunk.len() >= SUB_IIFE_CHUNK_STMTS
                                                || chunk_chars + len >= SUB_IIFE_CHUNK_CHARS)
                                        {
                                            flush_chunk(&mut units, &mut chunk, &mut chunk_chars);
                                        }
                                        chunk.push(s);
                                        chunk_chars += len;
                                        if chunk_chars >= SUB_IIFE_CHUNK_CHARS {
                                            flush_chunk(&mut units, &mut chunk, &mut chunk_chars);
                                        }
                                    }
                                    st = s.get_next(ast);
                                }
                                flush_chunk(&mut units, &mut chunk, &mut chunk_chars);
                                if let Some(stamp) = script_stamp {
                                    cached_script_units
                                        .insert(c, (stamp, Arc::from(&units[script_start..])));
                                }
                            } else if is_externs
                                && c.is_script(ast)
                                && let Some(rest) =
                                    bundled.as_mut().and_then(|b| b.add_script(ast, c))
                            {
                                let nodes: Vec<NodeId> =
                                    std::iter::successors(rest, |n| n.get_next(ast)).collect();
                                if !nodes.is_empty() {
                                    units.push(OptCallUnit {
                                        script: Some(c),
                                        parent: Some(c),
                                        nodes: Arc::from(nodes),
                                        chars: 0,
                                        visit_only: false,
                                    });
                                }
                            } else {
                                units.push(OptCallUnit {
                                    script: None,
                                    parent: Some(tree),
                                    nodes: Arc::from([c]),
                                    chars: c.get_length(ast).max(0) as usize,
                                    visit_only: false,
                                });
                            }
                        }
                        child = c.get_next(ast);
                    }
                } else if !tree.is_script(ast) || consider_externs || !tree.is_from_externs(ast) {
                    units.push(OptCallUnit {
                        script: None,
                        parent: tree.get_parent(ast),
                        nodes: Arc::from([tree]),
                        chars: tree.get_length(ast).max(0) as usize,
                        visit_only: false,
                    });
                }
            }
            if use_unit_cache {
                compiler.optimize_calls_unit_cache.cached_script_units = cached_script_units;
            }
        }

        let root_chars = root_source_chars(&compiler.ast, root);

        if !consider_externs && *UNIT_CACHE_MODE != UnitCacheMode::Off {
            let meta = Self::collect_with_unit_cache(
                compiler,
                &units,
                root_chars,
                global_scope,
                &extern_props,
                accessor_summary,
                references,
            );
            return (Some(meta), true);
        }

        let extern_props_pool = if !consider_externs {
            let mut p = PoolBitSet::default();
            for prop in extern_props.iter() {
                p.insert(prop);
            }
            Some(p)
        } else {
            None
        };

        // Rust-only (performance divergence): scale worker count with actual walked source volume
        // (`walk_chars`, excluding skipped bundled externs) and user program size so small/medium
        // compiles never lose time to thread spawns or duplicate per-worker maps.
        let walk_chars: usize = units.iter().map(|u| u.chars).sum();
        let threads = if consider_externs {
            if root_chars < 1_000_000 {
                1
            } else {
                let max_t = if root_chars < 2_000_000 { 4 } else { 8 };
                parallel_thread_count_for_chars(units.len(), 4, walk_chars, 500_000, max_t)
            }
        } else {
            parallel_thread_count_for_chars(units.len(), 4, walk_chars, 500_000, 8)
        };

        if threads <= 1 {
            let mut global_names = LookupSet::<JsString>::default();
            let mut global_name_bloom = Box::new([0u64; BLOOM32K_WORDS]);
            let mut global_name_pool = PoolBitSet::default();
            for var in global_scope.get_var_iterable(compiler) {
                if consider_externs || !var.is_extern(compiler) {
                    let name = var.get_name(compiler);
                    bloom32k_insert(&mut global_name_bloom, &name);
                    global_name_pool.insert(&name);
                    global_names.insert(name);
                }
            }
            let err = {
                let ast: &Ast = &compiler.ast;
                let coding_convention = compiler.get_coding_convention();
                let mut builder = ReferenceMapBuilder {
                    ast,
                    coding_convention,
                    extern_props: &extern_props,
                    extern_props_bloom: None,
                    extern_props_pool: extern_props_pool.as_ref(),
                    global_names: Some(&global_names),
                    name_universe: None,
                    global_name_bloom: &global_name_bloom,
                    global_name_pool: Some(&global_name_pool),
                    consider_externs,
                    current_script: None,
                    current_node: None,
                    names: std::mem::take(&mut references.names),
                    props: std::mem::take(&mut references.props),
                    rec_names: None,
                    rec_props: None,
                    untracked_names: None,
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    for unit in &units {
                        if unit.script.is_some() {
                            builder.current_script = unit.script;
                        }
                        if unit.visit_only {
                            for &node in unit.nodes.iter() {
                                builder.visit(node, node.get_token(ast));
                            }
                        } else {
                            for &node in unit.nodes.iter() {
                                builder.walk_node(node, true);
                            }
                        }
                    }
                }));
                references.names = builder.names;
                references.props = builder.props;
                result.err().map(|payload| WalkFailure {
                    script: builder.current_script,
                    node: builder.current_node,
                    payload,
                })
            };
            if let Some(fail) = err {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    fail.script,
                    fail.node,
                    fail.payload,
                );
            }
            if let Some(bundled) = bundled {
                bundled.add_definitions(&compiler.ast, references, |name| {
                    global_names.contains(name)
                });
            }
            return (None, false);
        }

        // Partition `units` into char-balanced contiguous slices across worker buckets and record
        // references via `IdSymRecorder` (names) + `SymRecorder` (props keyed by `interned_pool_id`,
        // zero UTF-16 hashing or `JsString::clone()` per reference), then parallel-radix-merge via
        // `full_merge_symbols`.
        let mut name_universe = SymbolUniverse::default();
        let mut global_name_bloom = Box::new([0u64; BLOOM32K_WORDS]);
        let mut global_name_pool = PoolBitSet::default();
        for var in global_scope.get_var_iterable(compiler) {
            if consider_externs || !var.is_extern(compiler) {
                let name = var.get_name(compiler);
                bloom32k_insert(&mut global_name_bloom, &name);
                global_name_pool.insert(&name);
                name_universe.intern_owned(name);
            }
        }
        let empty_prop_universe = SymbolUniverse::default();

        let weights: Vec<usize> = units.iter().map(|u| u.chars.max(1)).collect();
        let total_weight: usize = weights.iter().sum();
        let num_buckets = if units.len() >= threads * 4 {
            threads
        } else {
            (threads * 2).min(units.len())
        };
        let target_weight = (total_weight / num_buckets).max(1);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(num_buckets + 1);
        let mut start = 0usize;
        let mut acc = 0usize;
        for (k, &w) in weights.iter().enumerate() {
            acc += w;
            if acc >= target_weight && k + 1 < units.len() && ranges.len() + 1 < num_buckets {
                ranges.push((start, k + 1));
                start = k + 1;
                acc = 0;
            }
        }
        if start < units.len() {
            ranges.push((start, units.len()));
        }

        type SymBucket = (GroupedSymRefs, GroupedSymRefs, Vec<JsString>);
        let mut results: Vec<Option<Result<SymBucket, WalkFailure>>> =
            (0..ranges.len()).map(|_| None).collect();

        {
            let ast: &Ast = &compiler.ast;
            let coding_convention = compiler.get_coding_convention();
            let extern_props_ref = &*extern_props;
            let extern_props_pool_ref = extern_props_pool.as_ref();
            let name_universe_ref = &name_universe;
            let empty_prop_ref = &empty_prop_universe;
            let global_bloom_ref: &[u64; BLOOM32K_WORDS] = &global_name_bloom;
            let global_pool_ref = &global_name_pool;
            let units_ref = &units;
            let worker_batches = crate::parallel_parse::run_scoped_indexed(
                "closure-optcalls",
                threads,
                &ranges,
                |_idx, &(s, e)| {
                    let mut rec_names = IdSymRecorder::new();
                    let mut rec_props = SymRecorder::new(empty_prop_ref);
                    rec_names.start_unit(256);
                    rec_props.start_unit(1024);
                    let mut builder = ReferenceMapBuilder {
                        ast,
                        coding_convention,
                        extern_props: extern_props_ref,
                        extern_props_bloom: None,
                        extern_props_pool: extern_props_pool_ref,
                        global_names: None,
                        name_universe: Some(name_universe_ref),
                        global_name_bloom: global_bloom_ref,
                        global_name_pool: Some(global_pool_ref),
                        consider_externs,
                        current_script: None,
                        current_node: None,
                        names: IndexMap::default(),
                        props: IndexMap::default(),
                        rec_names: Some(&mut rec_names),
                        rec_props: Some(&mut rec_props),
                        untracked_names: None,
                    };
                    let res = catch_unwind(AssertUnwindSafe(|| {
                        for unit in &units_ref[s..e] {
                            if unit.script.is_some() {
                                builder.current_script = unit.script;
                            }
                            if unit.visit_only {
                                for &node in unit.nodes.iter() {
                                    builder.visit(node, node.get_token(ast));
                                }
                            } else {
                                for &node in unit.nodes.iter() {
                                    builder.walk_node(node, true);
                                }
                            }
                        }
                    }));
                    let out = match res {
                        Ok(()) => {
                            let names = rec_names.finish_unit();
                            let props = rec_props.finish_unit();
                            Ok((names, props, rec_props.local_strings))
                        }
                        Err(payload) => Err(WalkFailure {
                            script: builder.current_script,
                            node: builder.current_node,
                            payload,
                        }),
                    };
                    Some(out)
                },
            );
            for batch in worker_batches {
                for (idx, out) in batch {
                    results[idx] = Some(out);
                }
            }
        }

        let mut prop_universe = SymbolUniverse::default();
        let mut bucket_entries: Vec<Arc<UnitReferences>> = Vec::with_capacity(results.len());
        for slot in results {
            match slot.expect("every bucket processed") {
                Ok((names, mut props, local_props)) => {
                    let remap: Vec<u32> = local_props
                        .into_iter()
                        .map(|s| prop_universe.intern_owned(s))
                        .collect();
                    props.remap_local(&remap);
                    bucket_entries.push(Arc::new(UnitReferences {
                        script: None,
                        parent: None,
                        visit_only: false,
                        global_gen: 0,
                        extra_nodes: None,
                        stamps: Arc::from([]),
                        names,
                        props: Arc::new(props),
                        quoted: Arc::from([]),
                        untracked_bloom: [0; 4],
                        max_untracked_pid: 0,
                        has_non_interned_untracked: false,
                    }));
                }
                Err(fail) => {
                    NodeTraversal::throw_unexpected_exception_at(
                        compiler,
                        fail.script,
                        fail.node,
                        fail.payload,
                    );
                }
            }
        }

        let all_names_allowed = vec![true; name_universe.len()];
        let mut is_not_accessor_prop = vec![true; prop_universe.len()];
        for accessor_name in accessor_summary.get_accessors().keys() {
            if let Some(id) = prop_universe.get_id(accessor_name) {
                is_not_accessor_prop[id as usize] = false;
            }
        }
        let merge_threads = threads.min(4);
        let entries_ref = &bucket_entries;
        let name_uni_ref = &name_universe;
        let prop_uni_ref = &prop_universe;
        let names_allowed_ref = &all_names_allowed;
        let props_allowed_ref = &is_not_accessor_prop;
        let ((merged_names, _), (merged_props, _)) = closure_rhino::helper_threads::run_beside(
            std::thread::Builder::new(),
            || full_merge_symbols(entries_ref, name_uni_ref, names_allowed_ref, false, 1),
            || {
                full_merge_symbols(
                    entries_ref,
                    prop_uni_ref,
                    props_allowed_ref,
                    true,
                    merge_threads,
                )
            },
        );
        references.names = merged_names;
        references.props = merged_props;
        let has_bundled = bundled.is_some();
        if let Some(bundled) = bundled {
            bundled.add_definitions(&compiler.ast, references, |name| {
                name_universe.get_id(name).is_some()
            });
        }
        (None, !has_bundled)
    }

    /// Rust-only (performance divergence): `collect` with persistent `u32` symbol IDs, per-unit
    /// reference caching, parallel radix merging, and direct untouched-symbol reuse across runs.
    #[allow(clippy::too_many_arguments)]
    fn collect_with_unit_cache(
        compiler: &mut AbstractCompiler,
        units: &[OptCallUnit],
        root_chars: usize,
        global_scope: ScopeId,
        extern_props: &Arc<IndexSet<JsString>>,
        accessor_summary: &AccessorSummary,
        references: &mut ReferenceMap,
    ) -> CollectedMeta {
        use crate::syntactic_scope_cache::SyntacticScopeCache;
        use std::sync::atomic::{AtomicUsize, Ordering};
        // Brings the change stamps (including `nested_stamps`) up to date.
        if let Some(unit) = units.first() {
            SyntacticScopeCache::subtree_stamp(compiler, unit.nodes[0]);
        }
        let set_props = compiler.get_extern_property_set_js().cloned();
        let mut cache = std::mem::take(&mut compiler.optimize_calls_unit_cache);
        let same_props = match (&cache.extern_props, &set_props) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_props {
            cache.units.clear();
            cache.prev_merged = None;
            cache.extern_props_bloom.fill(0);
            cache.extern_props_pool.clear();
            if let Some(ref props) = set_props {
                for p in props.iter() {
                    bloom64k_insert(&mut cache.extern_props_bloom, p);
                    cache.extern_props_pool.insert(p);
                }
            }
        }
        // Pre-intern all current non-extern global names into `cache.name_universe` and build
        // `is_global_name` in a single pass over `global_scope`.
        let prev_global_gen = cache.tracked_global_gen;
        let next_global_gen = prev_global_gen.wrapping_add(1).max(1);
        let mut added_global_name = false;
        let mut is_global_name = vec![false; cache.name_universe.len()];
        for var in global_scope.get_var_iterable(compiler) {
            if !var.is_extern(compiler) {
                let name = var.get_name(compiler);
                let id = if let Some(id) = cache.name_universe.get_id(&name) {
                    id
                } else {
                    if prev_global_gen > 0 {
                        cache.added_globals_history.push(AddedGlobalEntry {
                            global_gen: next_global_gen,
                            pool_id: name.interned_pool_id(),
                            hashes: untracked_bloom_hashes(&name),
                        });
                    }
                    bloom32k_insert(&mut cache.tracked_global_bloom, &name);
                    cache.tracked_global_pool.insert(&name);
                    added_global_name = true;
                    cache.name_universe.intern_owned(name)
                };
                if id as usize >= is_global_name.len() {
                    is_global_name.resize(id as usize + 1, false);
                }
                is_global_name[id as usize] = true;
            }
        }
        if added_global_name || prev_global_gen == 0 {
            cache.tracked_global_gen = next_global_gen;
        }
        let tracked_global_gen = cache.tracked_global_gen;

        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let check_threads = if !cache.units.is_empty() && units.len() >= 4096 {
            parallel_thread_count_for_chars(units.len(), 2048, root_chars, 1_000_000, 8)
        } else {
            1
        };
        let mut entries: Vec<Option<Arc<UnitReferences>>> =
            (0..units.len()).map(|_| None).collect();
        let mut names_only_base: Vec<Option<Arc<UnitReferences>>> =
            (0..units.len()).map(|_| None).collect();
        if check_threads >= 2 {
            let chunk_size = (units.len() / (check_threads * 4)).clamp(32, 256);
            let mut ranges: Vec<(usize, usize)> =
                Vec::with_capacity(units.len().div_ceil(chunk_size));
            let mut s = 0;
            while s < units.len() {
                let e = (s + chunk_size).min(units.len());
                ranges.push((s, e));
                s = e;
            }
            let ast: &Ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            let cache_units = &cache.units;
            let added_history = &cache.added_globals_history;
            let batches = crate::parallel_parse::run_scoped_indexed(
                "closure-optcalls-chk",
                check_threads,
                &ranges,
                |_, &(s, e)| {
                    let mut hits = Vec::new();
                    for (offset, unit) in units[s..e].iter().enumerate() {
                        if let Some(entry) = cache_units.get(&unit.nodes[0])
                            && entry.is_current(
                                ast,
                                scope_cache,
                                unit.script,
                                unit.parent,
                                unit.visit_only,
                                &unit.nodes[1..],
                            )
                        {
                            let full_hit = entry.global_gen == tracked_global_gen
                                || entry.unaffected_by_added_globals(added_history);
                            hits.push((s + offset, full_hit, Arc::clone(entry)));
                        }
                    }
                    (!hits.is_empty()).then_some(hits)
                },
            );
            for batch in batches {
                for (_, hits) in batch {
                    for (idx, full_hit, entry) in hits {
                        if full_hit {
                            entries[idx] = Some(entry);
                        } else {
                            names_only_base[idx] = Some(entry);
                        }
                    }
                }
            }
        } else {
            let ast: &Ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            let added_history = &cache.added_globals_history;
            for (idx, unit) in units.iter().enumerate() {
                if let Some(entry) = cache.units.get(&unit.nodes[0])
                    && entry.is_current(
                        ast,
                        scope_cache,
                        unit.script,
                        unit.parent,
                        unit.visit_only,
                        &unit.nodes[1..],
                    )
                {
                    if entry.global_gen == tracked_global_gen
                        || entry.unaffected_by_added_globals(added_history)
                    {
                        entries[idx] = Some(Arc::clone(entry));
                    } else {
                        names_only_base[idx] = Some(Arc::clone(entry));
                    }
                }
            }
        }

        // `(unit_idx, names_only)`: when `names_only` is true (only `tracked_global_gen` bumped),
        // we skip `props`/`quoted` completely and reuse `Arc::clone(&old.props)`.
        let stale: Vec<(usize, bool)> = (0..units.len())
            .filter_map(|i| {
                if verify {
                    Some((i, false))
                } else if entries[i].is_some() {
                    None
                } else if names_only_base[i].is_some() {
                    Some((i, true))
                } else {
                    Some((i, false))
                }
            })
            .collect();
        let previous_sizes: Vec<[usize; 3]> = stale
            .iter()
            .map(|&(i, _)| {
                cache.units.get(&units[i].nodes[0]).map_or([0; 3], |entry| {
                    [
                        entry.names.keys.len(),
                        entry.props.keys.len(),
                        entry.quoted.len(),
                    ]
                })
            })
            .collect();

        // The script a walk in order has at the start of each unit (for a failure report).
        let mut script_before = Vec::with_capacity(units.len());
        let mut last_script = None;
        for unit in units {
            if unit.script.is_some() {
                last_script = unit.script;
            }
            script_before.push(last_script);
        }

        #[allow(clippy::too_many_arguments)]
        fn walk_unit<'a, 'u>(
            ast: &'a Ast,
            coding_convention: &'a dyn CodingConvention,
            extern_props: &'a IndexSet<JsString>,
            extern_props_bloom: &'a [u64; BLOOM64K_WORDS],
            extern_props_pool: &'a PoolBitSet,
            name_universe: &'a SymbolUniverse,
            tracked_bloom: &'a [u64; BLOOM32K_WORDS],
            tracked_pool: &'a PoolBitSet,
            tracked_global_gen: u32,
            unit: &OptCallUnit,
            script_before: Option<NodeId>,
            prev_sizes: [usize; 3],
            rec_names: &mut IdSymRecorder,
            rec_props: &mut SymRecorder<'a, 'u>,
            untracked: &mut UntrackedNameTracker,
        ) -> Result<UnitReferences, WalkFailure> {
            let [names_cap, props_cap, quoted_cap] = prev_sizes;
            rec_names.start_unit(names_cap);
            rec_props.start_unit(props_cap);
            untracked.clear();
            let extra_nodes: Option<Arc<[NodeId]>> =
                (unit.nodes.len() > 1).then(|| Arc::from(&unit.nodes[1..]));
            let mut builder = ReferenceMapBuilder {
                ast,
                coding_convention,
                extern_props,
                extern_props_bloom: Some(extern_props_bloom),
                extern_props_pool: Some(extern_props_pool),
                global_names: None,
                name_universe: Some(name_universe),
                global_name_bloom: tracked_bloom,
                global_name_pool: Some(tracked_pool),
                consider_externs: false,
                current_script: script_before,
                current_node: None,
                names: IndexMap::default(),
                props: IndexMap::default(),
                rec_names: Some(rec_names),
                rec_props: Some(rec_props),
                untracked_names: Some(untracked),
            };
            let mut quoted_vec = Vec::with_capacity(quoted_cap);
            match catch_unwind(AssertUnwindSafe(|| {
                if unit.visit_only {
                    for &n in unit.nodes.iter() {
                        builder.visit_recording_quoted(n, n.get_token(ast), &mut quoted_vec);
                    }
                } else {
                    for &n in unit.nodes.iter() {
                        builder.walk_node_recording_quoted(n, &mut quoted_vec);
                    }
                }
            })) {
                Ok(()) => {
                    let names = builder.rec_names.as_mut().unwrap().finish_unit();
                    let props = Arc::new(builder.rec_props.as_mut().unwrap().finish_unit());
                    let u = builder.untracked_names.as_ref().unwrap();
                    Ok(UnitReferences {
                        script: unit.script,
                        parent: unit.parent,
                        visit_only: unit.visit_only,
                        global_gen: tracked_global_gen,
                        extra_nodes,
                        stamps: Arc::from([]),
                        names,
                        props,
                        quoted: Arc::from(quoted_vec),
                        untracked_bloom: u.bloom,
                        max_untracked_pid: u.max_pid,
                        has_non_interned_untracked: u.has_non_interned,
                    })
                }
                Err(payload) => Err(WalkFailure {
                    script: builder.current_script,
                    node: builder.current_node,
                    payload,
                }),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn walk_unit_names_only<'a>(
            ast: &'a Ast,
            coding_convention: &'a dyn CodingConvention,
            extern_props: &'a IndexSet<JsString>,
            name_universe: &'a SymbolUniverse,
            tracked_bloom: &'a [u64; BLOOM32K_WORDS],
            tracked_pool: &'a PoolBitSet,
            tracked_global_gen: u32,
            unit: &OptCallUnit,
            script_before: Option<NodeId>,
            old: &Arc<UnitReferences>,
            rec_names: &mut IdSymRecorder,
            untracked: &mut UntrackedNameTracker,
        ) -> Result<UnitReferences, WalkFailure> {
            rec_names.start_unit(old.names.keys.len());
            untracked.clear();
            let mut builder = ReferenceMapBuilder {
                ast,
                coding_convention,
                extern_props,
                extern_props_bloom: None,
                extern_props_pool: None,
                global_names: None,
                name_universe: Some(name_universe),
                global_name_bloom: tracked_bloom,
                global_name_pool: Some(tracked_pool),
                consider_externs: false,
                current_script: script_before,
                current_node: None,
                names: IndexMap::default(),
                props: IndexMap::default(),
                rec_names: Some(rec_names),
                rec_props: None,
                untracked_names: Some(untracked),
            };
            match catch_unwind(AssertUnwindSafe(|| {
                if unit.visit_only {
                    for &n in unit.nodes.iter() {
                        builder.visit_names_only(n, n.get_token(ast));
                    }
                } else {
                    for &n in unit.nodes.iter() {
                        builder.walk_node_names_only(n);
                    }
                }
            })) {
                Ok(()) => {
                    let names = builder.rec_names.as_mut().unwrap().finish_unit();
                    let u = builder.untracked_names.as_ref().unwrap();
                    Ok(UnitReferences {
                        script: old.script,
                        parent: old.parent,
                        visit_only: old.visit_only,
                        global_gen: tracked_global_gen,
                        extra_nodes: old.extra_nodes.clone(),
                        stamps: Arc::clone(&old.stamps),
                        names,
                        props: Arc::clone(&old.props),
                        quoted: Arc::clone(&old.quoted),
                        untracked_bloom: u.bloom,
                        max_untracked_pid: u.max_pid,
                        has_non_interned_untracked: u.has_non_interned,
                    })
                }
                Err(payload) => Err(WalkFailure {
                    script: builder.current_script,
                    node: builder.current_node,
                    payload,
                }),
            }
        }

        let stale_chars: usize = stale.iter().map(|&(i, _)| units[i].chars.min(65_536)).sum();
        let threads = if root_chars < 1_000_000 {
            1
        } else {
            let min_c = if root_chars >= 8_000_000 {
                500_000
            } else {
                800_000
            };
            let max_t = if root_chars >= 8_000_000 { 8 } else { 4 };
            parallel_thread_count_for_chars(stale.len(), 4, stale_chars, min_c, max_t)
        };

        /// One worker thread's walked chunks plus its single deduplicated local property string
        /// table (names are pre-interned into `cache.name_universe`).
        struct WorkerFreshResult {
            chunks: Vec<(usize, Vec<UnitWalkResult>)>,
            local_props: Vec<JsString>,
        }
        let mut worker_results: Vec<WorkerFreshResult> = Vec::new();
        {
            let ast: &Ast = &compiler.ast;
            let coding_convention = compiler.get_coding_convention();
            let name_universe = &cache.name_universe;
            let prop_universe = &cache.prop_universe;
            let tracked_bloom: &[u64; BLOOM32K_WORDS] = &cache.tracked_global_bloom;
            let tracked_pool: &PoolBitSet = &cache.tracked_global_pool;
            let extern_props_bloom: &[u64; BLOOM64K_WORDS] = &cache.extern_props_bloom;
            let extern_props_pool: &PoolBitSet = &cache.extern_props_pool;
            let names_only_ref = &names_only_base;
            if threads <= 1 {
                let mut rec_names = IdSymRecorder::new();
                let mut rec_props = SymRecorder::new(prop_universe);
                let mut untracked = UntrackedNameTracker::default();
                let mut out = Vec::with_capacity(stale.len());
                for (k, &(i, names_only)) in stale.iter().enumerate() {
                    let result = if names_only {
                        walk_unit_names_only(
                            ast,
                            coding_convention,
                            extern_props,
                            name_universe,
                            tracked_bloom,
                            tracked_pool,
                            tracked_global_gen,
                            &units[i],
                            script_before[i],
                            names_only_ref[i].as_ref().unwrap(),
                            &mut rec_names,
                            &mut untracked,
                        )
                        .map(|u| (u, true))
                    } else {
                        walk_unit(
                            ast,
                            coding_convention,
                            extern_props,
                            extern_props_bloom,
                            extern_props_pool,
                            name_universe,
                            tracked_bloom,
                            tracked_pool,
                            tracked_global_gen,
                            &units[i],
                            script_before[i],
                            previous_sizes[k],
                            &mut rec_names,
                            &mut rec_props,
                            &mut untracked,
                        )
                        .map(|u| (u, false))
                    };
                    let failed = result.is_err();
                    out.push(result);
                    if failed {
                        break;
                    }
                }
                worker_results.push(WorkerFreshResult {
                    chunks: vec![(0, out)],
                    local_props: rec_props.local_strings,
                });
            } else {
                // Partition `stale` into ~4x threads contiguous char-balanced slices and steal
                // them across `threads` persistent workers, each owning ONE recorder pair.
                let weights: Vec<usize> = stale
                    .iter()
                    .map(|&(i, names_only)| {
                        let base = units[i].chars.max(1);
                        if names_only { (base / 3).max(1) } else { base }
                    })
                    .collect();
                let total_weight: usize = weights.iter().sum();
                let target_buckets = (threads * 4).min(stale.len());
                let target_weight = (total_weight / target_buckets).max(1);
                let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(target_buckets + 1);
                let mut start = 0usize;
                let mut acc = 0usize;
                for (k, &w) in weights.iter().enumerate() {
                    acc += w;
                    if acc >= target_weight && k + 1 < stale.len() {
                        ranges.push((start, k + 1));
                        start = k + 1;
                        acc = 0;
                    }
                }
                if start < stale.len() {
                    ranges.push((start, stale.len()));
                }
                let worker_count = threads.min(ranges.len());
                let next = AtomicUsize::new(0);
                let ranges_ref = &ranges;
                let stale_ref = &stale;
                let script_before_ref = &script_before;
                let prev_sizes_ref = &previous_sizes;
                let extern_props_ref: &IndexSet<JsString> = extern_props;
                let run_worker = || -> WorkerFreshResult {
                    let mut rec_names = IdSymRecorder::new();
                    let mut rec_props = SymRecorder::new(prop_universe);
                    let mut untracked = UntrackedNameTracker::default();
                    let mut chunks = Vec::new();
                    loop {
                        let r_idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(s, e)) = ranges_ref.get(r_idx) else {
                            break;
                        };
                        let mut out = Vec::with_capacity(e - s);
                        for (offset, &(i, names_only)) in stale_ref[s..e].iter().enumerate() {
                            let result = if names_only {
                                walk_unit_names_only(
                                    ast,
                                    coding_convention,
                                    extern_props_ref,
                                    name_universe,
                                    tracked_bloom,
                                    tracked_pool,
                                    tracked_global_gen,
                                    &units[i],
                                    script_before_ref[i],
                                    names_only_ref[i].as_ref().unwrap(),
                                    &mut rec_names,
                                    &mut untracked,
                                )
                                .map(|u| (u, true))
                            } else {
                                walk_unit(
                                    ast,
                                    coding_convention,
                                    extern_props_ref,
                                    extern_props_bloom,
                                    extern_props_pool,
                                    name_universe,
                                    tracked_bloom,
                                    tracked_pool,
                                    tracked_global_gen,
                                    &units[i],
                                    script_before_ref[i],
                                    prev_sizes_ref[s + offset],
                                    &mut rec_names,
                                    &mut rec_props,
                                    &mut untracked,
                                )
                                .map(|u| (u, false))
                            };
                            let failed = result.is_err();
                            out.push(result);
                            if failed {
                                break;
                            }
                        }
                        chunks.push((s, out));
                    }
                    WorkerFreshResult {
                        chunks,
                        local_props: rec_props.local_strings,
                    }
                };
                worker_results.extend(closure_rhino::helper_threads::run_on_threads(
                    worker_count,
                    || crate::parallel_parse::worker_thread("closure-optcalls"),
                    run_worker,
                ));
            }
        }

        // Intern each worker thread's newly discovered prop strings once (<= 8 tables) and remap.
        let mut fresh: Vec<Option<Result<(UnitReferences, bool), WalkFailure>>> =
            (0..stale.len()).map(|_| None).collect();
        for wr in worker_results {
            let prop_remap: Vec<u32> = wr
                .local_props
                .into_iter()
                .map(|s| cache.prop_universe.intern_owned(s))
                .collect();
            for (chunk_start, out_units) in wr.chunks {
                for (k, mut res) in out_units.into_iter().enumerate() {
                    if let Ok((walked, names_only)) = &mut res
                        && !*names_only
                        && !prop_remap.is_empty()
                    {
                        Arc::get_mut(&mut walked.props)
                            .expect("fresh props Arc is unique")
                            .remap_local(&prop_remap);
                    }
                    fresh[chunk_start + k] = Some(res);
                }
            }
        }

        for (k, &(i, _)) in stale.iter().enumerate() {
            match fresh[k].take() {
                Some(Ok((mut walked, names_only))) => {
                    if !names_only {
                        let scope_cache = &compiler.syntactic_scope_cache;
                        walked.stamps = units[i]
                            .nodes
                            .iter()
                            .map(|&n| (n, scope_cache.recorded_deep_stamp(n)))
                            .collect();
                    }
                    if verify && let Some(cached) = &entries[i] {
                        assert!(
                            cached.names == walked.names
                                && *cached.props == *walked.props
                                && cached.quoted == walked.quoted,
                            "OptimizeCalls unit cache: cached references of {} differ from a walk",
                            units[i].nodes[0].to_string(compiler)
                        );
                    } else if verify && let Some(old) = &names_only_base[i] {
                        assert!(
                            *old.props == *walked.props && old.quoted == walked.quoted,
                            "OptimizeCalls unit cache: cached props of {} differ after global_gen bump",
                            units[i].nodes[0].to_string(compiler)
                        );
                        walked.props = Arc::clone(&old.props);
                        entries[i] = Some(Arc::new(walked));
                    } else {
                        entries[i] = Some(Arc::new(walked));
                    }
                }
                Some(Err(fail)) => {
                    NodeTraversal::throw_unexpected_exception_at(
                        compiler,
                        fail.script,
                        fail.node,
                        fail.payload,
                    );
                }
                // Not reached: an earlier unit of the bucket failed.
                None => {}
            }
        }

        let final_entries: Vec<Arc<UnitReferences>> = entries
            .into_iter()
            .map(|e| e.expect("every unit has a current entry"))
            .collect();

        // Build O(1) dense filter for non-accessor props (`is_global_name` was built above).
        let mut is_not_accessor_prop = vec![true; cache.prop_universe.len()];
        for accessor_name in accessor_summary.get_accessors().keys() {
            if let Some(id) = cache.prop_universe.get_id(accessor_name) {
                is_not_accessor_prop[id as usize] = false;
            }
        }

        let total_keys: usize = final_entries
            .iter()
            .map(|e| e.names.keys.len() + e.props.keys.len())
            .sum();
        let merge_threads = if verify && total_keys >= 64 {
            parallel_thread_count(total_keys, 32, 4).max(2)
        } else {
            parallel_thread_count_for_chars(total_keys, 32_768, root_chars, 1_000_000, 4)
        };

        fn align_by_ptr<F: Fn(&Arc<UnitReferences>) -> usize>(
            prev: &[Arc<UnitReferences>],
            cur: &[Arc<UnitReferences>],
            ptr_of: F,
        ) -> Option<(Vec<u32>, Vec<bool>)> {
            let prev_len = prev.len();
            let cur_len = cur.len();
            let mut old_to_new = vec![u32::MAX; prev_len];
            let mut new_matched = vec![false; cur_len];
            if prev_len == cur_len {
                let mut all_in_place = true;
                for i in 0..cur_len {
                    if ptr_of(&prev[i]) == ptr_of(&cur[i]) {
                        old_to_new[i] = i as u32;
                        new_matched[i] = true;
                    } else {
                        all_in_place = false;
                    }
                }
                if all_in_place {
                    return Some((old_to_new, new_matched));
                }
                let mut prev_ptrs: LookupMap<usize, u32> = LookupMap::with_capacity(prev_len);
                for (old_i, e) in prev.iter().enumerate() {
                    if old_to_new[old_i] == u32::MAX {
                        prev_ptrs.insert(ptr_of(e), old_i as u32);
                    }
                }
                let mut last_old: Option<u32> = None;
                for (new_i, e) in cur.iter().enumerate() {
                    if new_matched[new_i] {
                        let old_i = new_i as u32;
                        if last_old.is_some_and(|lo| old_i <= lo) {
                            return None;
                        }
                        last_old = Some(old_i);
                    } else if let Some(&old_i) = prev_ptrs.get(&ptr_of(e)) {
                        if last_old.is_some_and(|lo| old_i <= lo) {
                            return None;
                        }
                        old_to_new[old_i as usize] = new_i as u32;
                        new_matched[new_i] = true;
                        last_old = Some(old_i);
                    }
                }
                return Some((old_to_new, new_matched));
            }
            let mut prev_ptrs: LookupMap<usize, u32> = LookupMap::with_capacity(prev_len);
            for (old_i, e) in prev.iter().enumerate() {
                prev_ptrs.insert(ptr_of(e), old_i as u32);
            }
            let mut last_old: Option<u32> = None;
            for (new_i, e) in cur.iter().enumerate() {
                if let Some(&old_i) = prev_ptrs.get(&ptr_of(e)) {
                    if last_old.is_some_and(|lo| old_i <= lo) {
                        return None;
                    }
                    old_to_new[old_i as usize] = new_i as u32;
                    new_matched[new_i] = true;
                    last_old = Some(old_i);
                }
            }
            Some((old_to_new, new_matched))
        }

        let prev_merged = cache.prev_merged.take();
        let (names, name_meta, props, prop_meta) = if let Some(prev) = prev_merged {
            let names_align =
                align_by_ptr(&prev.entries, &final_entries, |e| Arc::as_ptr(e) as usize);
            let props_align = align_by_ptr(&prev.entries, &final_entries, |e| {
                Arc::as_ptr(&e.props) as usize
            });

            let names_inc = names_align.map(|(old_to_new, new_matched)| {
                let mut dirty = vec![false; cache.name_universe.len()];
                let mut dirty_count = 0usize;
                let mut mark = |e: &UnitReferences| {
                    for &(sym_id, _, _) in &e.names.keys {
                        let s = sym_id as usize;
                        if !dirty[s]
                            && (is_global_name[s]
                                || prev.was_global_name.get(s).copied().unwrap_or(false))
                        {
                            dirty[s] = true;
                            dirty_count += 1;
                        }
                    }
                };
                for (old_i, e) in prev.entries.iter().enumerate() {
                    if old_to_new[old_i] == u32::MAX {
                        mark(e);
                    }
                }
                for (new_i, e) in final_entries.iter().enumerate() {
                    if !new_matched[new_i] {
                        mark(e);
                    }
                }
                for (s, &now_global) in is_global_name.iter().enumerate() {
                    let was_global = prev.was_global_name.get(s).copied().unwrap_or(false);
                    if was_global != now_global && !dirty[s] {
                        dirty[s] = true;
                        dirty_count += 1;
                    }
                }
                (old_to_new, dirty, dirty_count)
            });

            let props_inc = props_align.map(|(old_to_new, new_matched)| {
                let mut dirty = vec![false; cache.prop_universe.len()];
                let mut dirty_count = 0usize;
                let mut mark = |e: &UnitReferences| {
                    for &(sym_id, _, _) in &e.props.keys {
                        let s = sym_id as usize;
                        if !dirty[s]
                            && (is_not_accessor_prop[s]
                                || prev.was_not_accessor_prop.get(s).copied().unwrap_or(true))
                        {
                            dirty[s] = true;
                            dirty_count += 1;
                        }
                    }
                };
                for (old_i, e) in prev.entries.iter().enumerate() {
                    if old_to_new[old_i] == u32::MAX {
                        mark(e);
                    }
                }
                for (new_i, e) in final_entries.iter().enumerate() {
                    if !new_matched[new_i] {
                        mark(e);
                    }
                }
                let same_accessors = prev
                    .accessor_summary
                    .as_ref()
                    .zip(compiler.get_accessor_summary())
                    .is_some_and(|(a, b)| Arc::ptr_eq(a, b));
                if !same_accessors {
                    for (s, &now_ok) in is_not_accessor_prop.iter().enumerate() {
                        let was_ok = prev.was_not_accessor_prop.get(s).copied().unwrap_or(true);
                        if was_ok != now_ok && !dirty[s] {
                            dirty[s] = true;
                            dirty_count += 1;
                        }
                    }
                }
                (old_to_new, dirty, dirty_count)
            });

            let prev_names = prev.reference_map.names;
            let prev_props = prev.reference_map.props;
            let prev_name_meta = prev.name_meta;
            let prev_prop_meta = prev.prop_meta;
            let entries_ref = &final_entries;
            let name_uni_ref = &cache.name_universe;
            let prop_uni_ref = &cache.prop_universe;
            let is_global_ref = &is_global_name;
            let is_not_acc_ref = &is_not_accessor_prop;

            let run_names = |mt: usize| match names_inc {
                Some((ref old_to_new, ref dirty, dirty_count)) => incremental_update_symbols(
                    entries_ref,
                    name_uni_ref,
                    is_global_ref,
                    dirty,
                    dirty_count,
                    old_to_new,
                    prev_names,
                    prev_name_meta,
                    false,
                    mt,
                ),
                None => {
                    drop(prev_names);
                    drop(prev_name_meta);
                    full_merge_symbols(entries_ref, name_uni_ref, is_global_ref, false, mt)
                }
            };
            let run_props = |mt: usize| match props_inc {
                Some((ref old_to_new, ref dirty, dirty_count)) => incremental_update_symbols(
                    entries_ref,
                    prop_uni_ref,
                    is_not_acc_ref,
                    dirty,
                    dirty_count,
                    old_to_new,
                    prev_props,
                    prev_prop_meta,
                    true,
                    mt,
                ),
                None => {
                    drop(prev_props);
                    drop(prev_prop_meta);
                    full_merge_symbols(entries_ref, prop_uni_ref, is_not_acc_ref, true, mt)
                }
            };

            let names_needs_work = names_inc.as_ref().is_none_or(|(_, _, dc)| *dc > 0);
            let props_needs_work = props_inc.as_ref().is_none_or(|(_, _, dc)| *dc > 0);
            if merge_threads >= 2 && names_needs_work && props_needs_work {
                let ((n, nm), (p, pm)) = closure_rhino::helper_threads::run_beside(
                    std::thread::Builder::new(),
                    move || run_names(1),
                    || run_props(merge_threads),
                );
                (n, nm, p, pm)
            } else {
                let (n, nm) = run_names(1);
                let (p, pm) = run_props(merge_threads);
                (n, nm, p, pm)
            }
        } else {
            let entries_ref = &final_entries;
            let name_uni_ref = &cache.name_universe;
            let prop_uni_ref = &cache.prop_universe;
            let is_global_ref = &is_global_name;
            let is_not_acc_ref = &is_not_accessor_prop;
            if merge_threads >= 2 {
                let ((n, nm), (p, pm)) = closure_rhino::helper_threads::run_beside(
                    std::thread::Builder::new(),
                    || full_merge_symbols(entries_ref, name_uni_ref, is_global_ref, false, 1),
                    || {
                        full_merge_symbols(
                            entries_ref,
                            prop_uni_ref,
                            is_not_acc_ref,
                            true,
                            merge_threads,
                        )
                    },
                );
                (n, nm, p, pm)
            } else {
                let (n, nm) =
                    full_merge_symbols(entries_ref, name_uni_ref, is_global_ref, false, 1);
                let (p, pm) =
                    full_merge_symbols(entries_ref, prop_uni_ref, is_not_acc_ref, true, 1);
                (n, nm, p, pm)
            }
        };

        if verify {
            // Verify exact key order and exact `Vec<NodeId>` contents against a naive serial merge.
            let mut ref_names: IndexMap<JsString, Vec<NodeId>> = IndexMap::default();
            let mut ref_props: IndexMap<JsString, Vec<NodeId>> = IndexMap::default();
            for entry in &final_entries {
                for &(sym_id, st, en) in &entry.names.keys {
                    if is_global_name[sym_id as usize] {
                        let s = cache.name_universe.get_str(sym_id);
                        ref_names
                            .entry(s.clone())
                            .or_default()
                            .extend_from_slice(&entry.names.nodes[st as usize..en as usize]);
                    }
                }
                for &(sym_id, st, en) in &entry.props.keys {
                    if is_not_accessor_prop[sym_id as usize] {
                        let s = cache.prop_universe.get_str(sym_id);
                        ref_props
                            .entry(s.clone())
                            .or_default()
                            .extend_from_slice(&entry.props.nodes[st as usize..en as usize]);
                    }
                }
            }
            assert!(
                names.len() == ref_names.len()
                    && names
                        .iter()
                        .zip(ref_names.iter())
                        .all(|((ka, va), (kb, vb))| ka == kb && va == vb),
                "OptimizeCalls merge verify: names map differs from naive serial merge"
            );
            assert!(
                props.len() == ref_props.len()
                    && props
                        .iter()
                        .zip(ref_props.iter())
                        .all(|((ka, va), (kb, vb))| ka == kb && va == vb),
                "OptimizeCalls merge verify: props map differs from naive serial merge"
            );
        }

        references.names = names;
        references.props = props;
        cache.extern_props = set_props;
        if cache.units.is_empty() || cache.units.len() > units.len() * 2 + 256 {
            cache.units = units
                .iter()
                .zip(final_entries.iter())
                .map(|(unit, entry)| (unit.nodes[0], Arc::clone(entry)))
                .collect();
        } else {
            for &(i, _) in &stale {
                cache
                    .units
                    .insert(units[i].nodes[0], Arc::clone(&final_entries[i]));
            }
        }
        cache.prev_merged = None;
        compiler.optimize_calls_unit_cache = cache;

        CollectedMeta {
            entries: final_entries,
            is_global_name,
            is_not_accessor_prop,
            name_meta,
            prop_meta,
        }
    }

    // port: OptimizeCalls.ReferenceMapBuildingCallback#shouldTraverse
    fn walk_node(&mut self, n: NodeId, in_global_scope: bool) {
        let ast = self.ast;
        let token = n.get_token(ast);
        if token == Token::SCRIPT {
            if !((self.consider_externs && in_global_scope) || !n.is_from_externs(ast)) {
                return;
            }
            let prev_script = self.current_script;
            self.current_script = Some(n);
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.walk_node_in_script(c);
                child = c.get_next(ast);
            }
            self.current_script = prev_script;
            return;
        }
        if !in_global_scope {
            self.walk_node_in_script(n);
            return;
        }
        // Only `ROOT` (or a synthetic non-SCRIPT node at global scope) can have `SCRIPT` children.
        if token == Token::ROOT {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.walk_node(c, true);
                child = c.get_next(ast);
            }
            return;
        }
        self.walk_node_in_script(n);
    }

    fn walk_node_in_script(&mut self, n: NodeId) {
        self.walk_script::<true>(n, &mut |_, _| {});
    }

    fn walk_node_recording_quoted(&mut self, n: NodeId, quoted: &mut Vec<(NodeId, bool)>) {
        self.walk_script::<true>(n, &mut |key, is_quoted| quoted.push((key, is_quoted)));
    }

    fn walk_node_names_only(&mut self, n: NodeId) {
        let ast = self.ast;
        if n.is_root(ast) || n.is_script(ast) {
            self.walk_script::<false>(n, &mut |_, _| {});
            return;
        }
        static NAMES_AND_SUPER: TokenSet = TokenSet::of(&[Token::NAME, Token::SUPER]);
        n.skim_visits(ast, &NAMES_AND_SUPER, &mut |node, token| {
            self.visit_names_only(node, token);
        });
    }

    /// Rust-only (performance divergence): once inside a script the cached and
    /// uncached walks share this dispatch. Only the cached walk records which
    /// property keys were quoted. A names-only refresh reuses the saved properties.
    fn walk_script<const PROPS: bool>(
        &mut self,
        mut n: NodeId,
        quoted: &mut impl FnMut(NodeId, bool),
    ) {
        let ast = self.ast;
        'descend: loop {
            let token = n.get_token(ast);
            match token {
                Token::NUMBER
                | Token::STRINGLIT
                | Token::THIS
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::EMPTY
                | Token::REGEXP
                | Token::TEMPLATELIT_STRING
                | Token::BIGINT
                | Token::BREAK
                | Token::CONTINUE
                | Token::DEBUGGER => {}
                Token::NAME => {
                    if let Some(first) = n.get_first_child(ast) {
                        let mut child = Some(first);
                        while let Some(c) = child {
                            self.walk_script::<PROPS>(c, quoted);
                            child = c.get_next(ast);
                        }
                    }
                    self.maybe_add_name_reference(n, n);
                }
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    if let Some(c) = n.get_first_child(ast) {
                        self.walk_script::<PROPS>(c, quoted);
                    }
                    if PROPS {
                        self.maybe_add_prop_reference(n.get_string_ref(ast), n);
                    }
                }
                Token::CALL if PROPS => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk_script::<PROPS>(c, quoted);
                        child = c.get_next(ast);
                    }
                    let fn_name = n.get_first_child(ast).unwrap();
                    if self
                        .coding_convention
                        .is_property_rename_function(ast, fn_name)
                        && let Some(prop_name) = NodeUtil::get_argument_for_call_or_new(ast, n, 0)
                    {
                        self.maybe_add_prop_reference(prop_name.get_string_ref(ast), n);
                    }
                }
                Token::STRING_KEY
                | Token::GETTER_DEF
                | Token::SETTER_DEF
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_FIELD_DEF
                    if PROPS =>
                {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk_script::<PROPS>(c, quoted);
                        child = c.get_next(ast);
                    }
                    let is_quoted = n.is_quoted_string_key(ast);
                    quoted(n, is_quoted);
                    if !is_quoted {
                        self.maybe_add_prop_reference(n.get_string_ref(ast), n);
                    }
                }
                Token::SUPER => {
                    self.current_node = Some(n);
                    self.visit_super::<PROPS>(n);
                }
                Token::SCRIPT => {
                    if n.is_from_externs(ast) {
                        return;
                    }
                    let prev_script = self.current_script;
                    self.current_script = Some(n);
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk_script::<PROPS>(c, quoted);
                        child = c.get_next(ast);
                    }
                    self.current_script = prev_script;
                }
                Token::CLASS => {
                    let class_name = n.get_first_child(ast).unwrap();
                    let extends_clause = class_name.get_next(ast).unwrap();
                    let body = extends_clause.get_next(ast).unwrap();
                    self.walk_script::<PROPS>(extends_clause, quoted);
                    self.walk_script::<PROPS>(class_name, quoted);
                    self.walk_script::<PROPS>(body, quoted);
                }
                Token::CLASS_MEMBERS => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                            self.walk_script::<PROPS>(c.get_first_child(ast).unwrap(), quoted);
                        }
                        child = c.get_next(ast);
                    }
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        match c.get_token(ast) {
                            Token::COMPUTED_PROP => {
                                self.walk_script::<PROPS>(c.get_last_child(ast).unwrap(), quoted);
                            }
                            Token::COMPUTED_FIELD_DEF => {
                                if c.has_two_children(ast) {
                                    self.walk_script::<PROPS>(
                                        c.get_last_child(ast).unwrap(),
                                        quoted,
                                    );
                                }
                            }
                            _ => self.walk_script::<PROPS>(c, quoted),
                        }
                        child = c.get_next(ast);
                    }
                }
                _ => {
                    // There is no postorder action. Descend into the last child
                    // in place, keeping recursion only for earlier siblings.
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        child = c.get_next(ast);
                        if child.is_none() {
                            n = c;
                            continue 'descend;
                        }
                        self.walk_script::<PROPS>(c, quoted);
                    }
                }
            }
            break;
        }
    }

    #[inline]
    fn visit_names_only(&mut self, n: NodeId, token: Token) {
        match token {
            Token::NAME => self.maybe_add_name_reference(n, n),
            Token::SUPER => {
                self.current_node = Some(n);
                self.visit_super::<false>(n);
            }
            _ => {}
        }
    }

    // port: OptimizeCalls.ReferenceMapBuildingCallback#visitSuper
    fn visit_super<const PROPS: bool>(&mut self, super_node: NodeId) {
        let ast = self.ast;
        // Determine whether this is a super() constructor call.
        // If it is, identify the super class and record this as a reference to that.
        let parent = super_node.get_parent(ast).unwrap();
        if parent.is_call(ast) && super_node.is_first_child_of(ast, Some(parent)) {
            let enclosing_class = check_not_null!(NodeUtil::get_enclosing_class(ast, parent));
            let extends_node = enclosing_class.get_second_child(ast).unwrap();
            check_state!(
                !extends_node.is_empty(ast),
                "super call appears in class without extends clause"
            );
            if extends_node.is_name(ast) {
                self.maybe_add_name_reference(extends_node, super_node);
            } else if PROPS && extends_node.is_get_prop(ast) {
                // NOTE: Theoretically we could also include an optional chain getprop here, but
                // A) it's a runtime error if the value ends up being undefined, so that's bad code
                // B) the author is indicating uncertainty, so we should be cautious.
                self.maybe_add_prop_reference(extends_node.get_string_ref(ast), super_node);
            } // else we cannot tell what super() is referencing (e.g. `class extends getMixin() {`)
        }
    }

    // port: OptimizeCalls.ReferenceMapBuildingCallback#maybeAddNameReference
    #[inline]
    fn maybe_add_name_reference(&mut self, name_node: NodeId, n: NodeId) {
        let name = name_node.get_string_ref(self.ast);
        if let Some(pool) = self.global_name_pool
            && let Some(pid) = name.interned_pool_id()
        {
            match pool.contains_interned(pid) {
                Some(false) => {
                    if let Some(tracker) = &mut self.untracked_names {
                        tracker.record(name);
                    }
                    return;
                }
                Some(true) => {
                    if let Some(rec) = &mut self.rec_names {
                        if let Some(sym_id) = self.name_universe.unwrap().get_id_by_pool_id(pid) {
                            rec.record(sym_id, n);
                        } else if let Some(tracker) = &mut self.untracked_names {
                            tracker.record(name);
                        }
                        return;
                    }
                    if let Some(refs) = self.names.get_mut(name) {
                        refs.push(n);
                    } else {
                        self.names.insert(name.clone(), vec![n]);
                    }
                    return;
                }
                None => {}
            }
        }
        if !bloom32k_contains(self.global_name_bloom, name) {
            if let Some(tracker) = &mut self.untracked_names {
                tracker.record(name);
            }
            return;
        }
        if let Some(rec) = &mut self.rec_names {
            if let Some(sym_id) = self.name_universe.unwrap().get_id(name) {
                rec.record(sym_id, n);
            } else if let Some(tracker) = &mut self.untracked_names {
                tracker.record(name);
            }
            return;
        }
        if self.global_names.unwrap().contains(name) {
            if let Some(refs) = self.names.get_mut(name) {
                refs.push(n);
            } else {
                self.names.insert(name.clone(), vec![n]);
            }
        }
    }

    // port: OptimizeCalls.ReferenceMapBuildingCallback#maybeAddPropReference
    #[inline]
    fn maybe_add_prop_reference(&mut self, name: &'a JsString, n: NodeId) {
        if !self.consider_externs {
            let mut checked = false;
            if let Some(pool) = self.extern_props_pool
                && let Some(pid) = name.interned_pool_id()
            {
                match pool.contains_interned(pid) {
                    Some(true) => return,
                    Some(false) => checked = true,
                    None => {}
                }
            }
            if !checked {
                let may_be_extern = match self.extern_props_bloom {
                    Some(bloom) => bloom64k_contains(bloom, name),
                    None => true,
                };
                if may_be_extern && self.extern_props.contains(name) {
                    return;
                }
            }
        }
        if let Some(rec) = &mut self.rec_props {
            rec.record(name, n);
            return;
        }
        if let Some(refs) = self.props.get_mut(name) {
            refs.push(n);
        } else {
            self.props.insert(name.clone(), vec![n]);
        }
    }

    // port: OptimizeCalls.ReferenceMapBuildingCallback#visit
    #[inline]
    fn visit(&mut self, n: NodeId, token: Token) {
        let ast = self.ast;
        match token {
            Token::NAME => {
                self.maybe_add_name_reference(n, n);
            }
            Token::OPTCHAIN_GETPROP | Token::GETPROP => {
                self.maybe_add_prop_reference(n.get_string_ref(ast), n);
            }
            Token::CALL => {
                // If we are using goog.reflect.objectProperty on this symbol, we will assume that
                // it gets referenced.
                let fn_name = n.get_first_child(ast).unwrap();
                if self
                    .coding_convention
                    .is_property_rename_function(ast, fn_name)
                {
                    let prop_name = NodeUtil::get_argument_for_call_or_new(ast, n, 0);
                    if let Some(prop_name) = prop_name {
                        self.maybe_add_prop_reference(prop_name.get_string_ref(ast), n);
                    }
                }
            }

            Token::STRING_KEY
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::MEMBER_FUNCTION_DEF
            | Token::MEMBER_FIELD_DEF
                // ignore quoted keys.
                if !n.is_quoted_string_key(ast) =>
            {
                self.maybe_add_prop_reference(n.get_string_ref(ast), n);
            }

            Token::SUPER => {
                self.current_node = Some(n);
                self.visit_super::<true>(n);
            }
            // Ignore quoted and computed keys.
            // TODO(johnlenz): support symbols.
            Token::COMPUTED_PROP
            | Token::COMPUTED_FIELD_DEF
            | Token::OPTCHAIN_GETELEM
            | Token::GETELEM
            // Don't worry about invisible accesses using object rest/spread. To be invoked there
            // would need to be downstream references that use the actual name. We'd see those.
            | Token::OBJECT_REST
            | Token::OBJECT_SPREAD => {}
            _ => {}
        }
    }

    #[inline]
    fn visit_recording_quoted(
        &mut self,
        n: NodeId,
        token: Token,
        quoted: &mut Vec<(NodeId, bool)>,
    ) {
        let ast = self.ast;
        match token {
            Token::NAME => {
                self.maybe_add_name_reference(n, n);
            }
            Token::OPTCHAIN_GETPROP | Token::GETPROP => {
                self.maybe_add_prop_reference(n.get_string_ref(ast), n);
            }
            Token::CALL => {
                let fn_name = n.get_first_child(ast).unwrap();
                if self
                    .coding_convention
                    .is_property_rename_function(ast, fn_name)
                {
                    let prop_name = NodeUtil::get_argument_for_call_or_new(ast, n, 0);
                    if let Some(prop_name) = prop_name {
                        self.maybe_add_prop_reference(prop_name.get_string_ref(ast), n);
                    }
                }
            }

            Token::STRING_KEY
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::MEMBER_FUNCTION_DEF
            | Token::MEMBER_FIELD_DEF => {
                let is_quoted = n.is_quoted_string_key(ast);
                quoted.push((n, is_quoted));
                if !is_quoted {
                    self.maybe_add_prop_reference(n.get_string_ref(ast), n);
                }
            }

            Token::SUPER => {
                self.current_node = Some(n);
                self.visit_super::<true>(n);
            }
            Token::COMPUTED_PROP
            | Token::COMPUTED_FIELD_DEF
            | Token::OPTCHAIN_GETELEM
            | Token::GETELEM
            | Token::OBJECT_REST
            | Token::OBJECT_SPREAD => {}
            _ => {}
        }
    }
}
