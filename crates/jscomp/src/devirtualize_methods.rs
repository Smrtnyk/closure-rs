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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/DevirtualizeMethods.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    coding_convention::CodingConvention,
    js_chunk::JSChunk,
    js_chunk_graph::JSChunkGraph,
    node_util::NodeUtil,
    optimize_calls::{CallGraphCompilerPass, ReferenceMap},
    parallel_parse::{
        ParallelAnalysisMode, parallel_thread_count, parallel_thread_count_for_chars,
        root_source_chars, run_scoped_indexed,
    },
};
use closure_rhino::fast_hash::{LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, Prop},
    token::Token,
};
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DevirtParallelMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DEVIRTUALIZE_PARALLEL=off` runs serial Java-order eligibility screening;
/// `=verify` runs parallel read-only screening and cross-checks every property against serial
/// screening before mutating the AST.
static DEVIRT_PARALLEL_MODE: LazyLock<DevirtParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DEVIRTUALIZE_PARALLEL").as_deref() {
            Ok("off") => DevirtParallelMode::Off,
            Ok("verify") => DevirtParallelMode::Verify,
            _ => DevirtParallelMode::On,
        },
    );

/// Rust-only (performance divergence): read-only environment shared across worker threads while
/// screening `DevirtualizeMethods` candidate properties.
struct DevirtScreenEnv<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    ctor_or_interface_globals: &'a LookupSet<JsString>,
    chunk_graph: Option<&'a JSChunkGraph>,
    script_chunks: &'a LookupMap<NodeId, Option<JSChunk>>,
    all_scripts_same_some_chunk: bool,
    all_scripts_have_chunk: bool,
    universal_dep_chunk: Option<&'a JSChunk>,
    use_typed_eq: bool,
}

struct DevirtCandidate {
    prop_idx: usize,
    canonical_definition_site: NodeId,
    call_sites: Vec<NodeId>,
}

/// Rust-only (performance divergence): single-pass replacement for the 3 separate AST walks in
/// `is_eligible_definition_function` (`super`, `#private` names, and own `arguments`).
fn function_has_disqualifying_body(ast: &Ast, definition_function: NodeId) -> bool {
    fn walk(ast: &Ast, node: NodeId, check_arguments: bool) -> bool {
        let tok = node.get_token(ast);
        match tok {
            Token::SUPER => return true,
            Token::NAME => {
                if check_arguments && node.get_string_ref(ast) == "arguments" {
                    return true;
                }
                if !node.has_children(ast) {
                    return false;
                }
            }
            Token::NUMBER
            | Token::STRINGLIT
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::THIS
            | Token::EMPTY
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return false,
            _ => {
                if node.is_private_identifier(ast) {
                    return true;
                }
            }
        }
        let next_check_args =
            check_arguments && !(tok == Token::FUNCTION && !node.is_arrow_function(ast));
        let mut child = node.get_first_child(ast);
        while let Some(c) = child {
            if walk(ast, c, next_check_args) {
                return true;
            }
            child = c.get_next(ast);
        }
        false
    }
    let params = NodeUtil::get_function_parameters(ast, definition_function);
    let body = NodeUtil::get_function_body(ast, definition_function);
    walk(ast, params, true) || walk(ast, body, true)
}

/// Rewrites prototype and static methods as global, free functions that take the receiver as
/// their first argument.
///
/// This transformation simplifies the call graph so smart name removal, cross chunk code motion
/// and other passes can do more.
///
/// To work effectively, this pass depends on DisambiguateProperties running first to do a lot of
/// heavy-lifting. It assumes that different methods will have unique names which in general isn't
/// true for source JavaScript.
///
/// This pass should only be used in production code if property and variable renaming are turned
/// on. Resulting code may also benefit from `--collapse_anonymous_functions` and
/// `--collapse_variable_declarations`
///
/// This pass only rewrites functions that are part of a type's prototype or are statics on a
/// ctor/interface function. A host of other preconditions must also be met. Functions that access
/// the "arguments" variable arguments object are not eligible for this optimization, for example.
///
/// For example:
///
/// ```text
///     A.prototype.accumulate = function(value) {
///       this.total += value; return this.total
///     }
///     var total = a.accumulate(2)
/// ```
///
/// will be rewritten as:
///
/// ```text
///     var accumulate = function(self, value) {
///       self.total += value; return self.total
///     }
///     var total = accumulate(a, 2)
/// ```
///
/// A similar transformation occurs for:
///
/// ```text
///     /** @constructor */
///     function A() { }
///
///     A.accumulate = function(value) {
///       this.total += value; return this.total
///     }
///     var total = a.accumulate(2)
/// ```
#[derive(Default)]
pub struct DevirtualizeMethods {
    // Java: `private ReferenceMap refMap;`, set once by process. The map is borrowed for the
    // duration of process only, so it is passed to the methods that read it; this flag keeps
    // Java's "called once" check.
    ref_map: bool,
}

impl DevirtualizeMethods {
    // port: DevirtualizeMethods#DevirtualizeMethods
    pub fn new() -> Self {
        Self { ref_map: false }
    }

    // port: DevirtualizeMethods#processReferenceList
    #[allow(clippy::if_same_then_else)] // Retain Java control flow.
    fn process_reference_list(
        &mut self,
        compiler: &mut AbstractCompiler,
        ref_map: &ReferenceMap,
        name: &JsString,
        sites: &[NodeId],
    ) {
        let functions_by_site = ReferenceMap::get_function_nodes(compiler, sites);
        if functions_by_site.is_empty() {
            return; // We can't devirtualize without a definition.
        }

        // Use the first definition to ensure that all invocations are after the definition
        // (temporally). It's  possible that if class `A` is defined after class `B` there are
        // calls to `A::foo` before `B::foo` is defined.
        let canonical_definition_site = *functions_by_site.keys().next().unwrap();

        let call_sites: Vec<NodeId> = sites
            .iter()
            .copied()
            // If a site has no associated functions, it must be a call site.
            .filter(|s| !functions_by_site.contains_key(s))
            .collect();
        if call_sites.is_empty() {
            return; // No need to devirtualize without calls.
        }

        // ImmutableListMultimap#values(): every value, keys in order.
        let functions: Vec<NodeId> = functions_by_site.values().flatten().copied().collect();

        // Check that this method is safe for devirtualization. These are in (estimated)
        // increasing order of cost.
        if !functions_by_site
            .keys()
            .all(|&s| self.is_eligible_definition_site(compiler, ref_map, name, s))
        {
            return;
        } else if !functions
            .iter()
            .all(|&f| Self::is_eligible_definition_function(compiler, f))
        {
            return;
        } else if !call_sites
            .iter()
            .all(|&c| Self::is_eligible_call_site(compiler, c, canonical_definition_site))
        {
            return;
        } else if !Self::all_definitions_equivalent(compiler, &functions) {
            // Remember that this is only valid because we already checked the scoping of the
            // definitions.
            return;
        }

        let devirtualized_name = Self::rewritten_method_name_of(name);
        let best_js_doc = NodeUtil::get_best_jsdoc_info(compiler, canonical_definition_site);
        let is_constant_name = best_js_doc.is_some_and(|info| info.is_constant());

        for call_site in call_sites {
            Self::rewrite_call(compiler, call_site, &devirtualized_name, is_constant_name);
        }
        // We only have to rewrite one definition. We've checked they're all identical so any of
        // them can replace the others. The un-rewritten ones will be dead-code eliminated.
        Self::rewrite_definition(
            compiler,
            canonical_definition_site,
            &devirtualized_name,
            is_constant_name,
        );
    }

    // port: DevirtualizeMethods#isPrototypeOrStaticMethodDefinition
    fn is_prototype_or_static_method_definition(
        &self,
        compiler: &mut AbstractCompiler,
        ref_map: &ReferenceMap,
        node: NodeId,
    ) -> bool {
        let parent = node.get_parent(compiler);
        let grandparent = node.get_grandparent(compiler);
        let (Some(parent), Some(grandparent)) = (parent, grandparent) else {
            return false;
        };

        match node.get_token(compiler) {
            Token::MEMBER_FUNCTION_DEF => {
                if NodeUtil::is_es6_constructor_member_function_def(compiler, node) {
                    return false; // Constructors aren't methods.
                }

                if parent.is_object_lit(compiler) {
                    // Case: `Foo.prototype = {
                    //          bar() { },
                    //        }`
                    return Self::is_prototype_object_lit(compiler, parent);
                }

                true // Case: `class Foo { bar() { } }`
            }
            Token::GETPROP => {
                // Case: `Foo.prototype.bar = function() { };
                if !node.is_first_child_of(compiler, Some(parent))
                    || !NodeUtil::is_expr_assign(compiler, grandparent)
                    || !parent
                        .get_last_child(compiler)
                        .unwrap()
                        .is_function(compiler)
                {
                    return false;
                }

                if NodeUtil::is_prototype_property(compiler, node) {
                    return true;
                }

                let receiver = node.get_first_child(compiler).unwrap();
                self.is_definitely_ctor_or_interface(compiler, ref_map, receiver)
            }
            Token::STRING_KEY => {
                // Case: `Foo.prototype = {
                //          bar: function() { },
                //        }`
                check_argument!(
                    parent.is_object_lit(compiler),
                    "%s",
                    parent.to_string(compiler)
                );

                Self::is_prototype_object_lit(compiler, parent)
                    && node
                        .get_first_child(compiler)
                        .unwrap()
                        .is_function(compiler)
            }
            _ => false,
        }
    }

    /// Returns whether `object_lit` is the value assigned in `Foo.prototype = {...}`.
    ///
    /// Methods on other object literals are not eligible: plain objects are routinely enumerated,
    /// copied, or mixed in, so removing a method from one is unsafe without the escape analysis
    /// that InlineAndCollapseProperties performs.
    // port: DevirtualizeMethods#isPrototypeObjectLit
    fn is_prototype_object_lit(compiler: &AbstractCompiler, object_lit: NodeId) -> bool {
        check_argument!(
            object_lit.is_object_lit(compiler),
            "%s",
            object_lit.to_string(compiler)
        );
        let parent = object_lit.get_parent(compiler).unwrap();
        object_lit.is_second_child_of(compiler, Some(parent))
            && NodeUtil::is_prototype_assignment(
                compiler,
                parent.get_first_child(compiler).unwrap(),
            )
    }

    // port: DevirtualizeMethods#isDefinitelyCtorOrInterface
    fn is_definitely_ctor_or_interface(
        &self,
        compiler: &mut AbstractCompiler,
        ref_map: &ReferenceMap,
        receiver: NodeId,
    ) -> bool {
        let Some(qname) = receiver.get_qualified_name(compiler) else {
            return false;
        };

        // It's safe to rely on the global scope because normalization has made all names unique.
        // No local will shadow a global name, and we're ok with missing some statics.
        let Some(var) = ref_map.get_global_scope().unwrap().get_var(compiler, qname) else {
            return false;
        };

        if var.is_class(compiler) {
            return true;
        }

        let jsdoc = var.get_jsdoc_info(compiler);
        match jsdoc {
            None => return false,
            Some(jsdoc) if jsdoc.is_constructor_or_interface() => {
                return true; // Case: `@constructor`, `@interface`, `@record`.
            }
            Some(_) => {}
        }

        false
    }

    /// Determines if a method definition site is eligible for rewrite as a global.
    ///
    /// In order to be eligible for rewrite, the definition site must:
    ///
    /// - Not be exported
    /// - Be for a prototype method
    // port: DevirtualizeMethods#isEligibleDefinitionSite
    fn is_eligible_definition_site(
        &self,
        compiler: &mut AbstractCompiler,
        ref_map: &ReferenceMap,
        name: &JsString,
        definition_site: NodeId,
    ) -> bool {
        match definition_site.get_token(compiler) {
            Token::GETPROP
            | Token::MEMBER_FUNCTION_DEF
            | Token::STRING_KEY
            | Token::MEMBER_FIELD_DEF => {}
            _ => {
                // No other node types are supported.
                panic!("{}", definition_site.to_string(compiler))
            }
        }

        // Exporting a method prevents rewrite.
        let coding_convention = compiler.get_coding_convention();
        if coding_convention.is_exported(name, /* local= */ false) {
            return false;
        }

        if !self.is_prototype_or_static_method_definition(compiler, ref_map, definition_site) {
            return false;
        }

        if definition_site.is_private_identifier(compiler) {
            // Private methods cannot be devirtualized with `#` in the global function name.
            return false;
        }

        true
    }

    /// Determines if a method definition function is eligible for rewrite as a global function.
    ///
    /// In order to be eligible for rewrite, the definition function must:
    ///
    /// - Be instantiated exactly once
    /// - Be the only possible implementation at a given site
    /// - Not refer to its `arguments`; no implicit varags
    /// - Not be an arrow function
    // port: DevirtualizeMethods#isEligibleDefinitionFunction
    fn is_eligible_definition_function(
        compiler: &AbstractCompiler,
        definition_function: NodeId,
    ) -> bool {
        let ast: &Ast = compiler;
        check_argument!(
            definition_function.is_function(ast),
            "%s",
            definition_function.to_string(ast)
        );

        if definition_function.is_arrow_function(ast) {
            return false;
        }

        let mut ancestor = definition_function.get_parent(ast);
        while let Some(a) = ancestor {
            // The definition must be made exactly once. (i.e. not in a loop, conditional, or
            // function)
            if Self::is_scoping_or_branching_construct(ast, a) {
                return false;
            }

            // TODO(nickreid): Support this so long as the definition doesn't reference the name.
            // We can't allow this in general because references to the local name:
            //  - won't be rewritten correctly
            //  - won't be the same across multiple definitions, even if they are node-wise
            //    identical.
            if a.is_class(ast) && Self::local_name_is_declared_by_class(ast, a) {
                return false;
            }
            ancestor = a.get_parent(ast);
        }

        if NodeUtil::has(
            ast,
            definition_function,
            &|ast: &Ast, n: NodeId| n.is_super(ast),
            &|_: &Ast, _: NodeId| true,
        ) {
            // TODO(b/120452418): Remove this when we have a rewrite for `super`. We punted
            // initially due to complexity.
            return false;
        }

        if NodeUtil::references_private_name(
            ast,
            NodeUtil::get_function_parameters(ast, definition_function),
        ) || NodeUtil::references_private_name(
            ast,
            NodeUtil::get_function_body(ast, definition_function),
        ) {
            // A method whose parameters or body use a `#private` name must stay inside its class.
            return false;
        }

        if NodeUtil::does_function_reference_own_arguments_object(ast, definition_function) {
            // Functions that access "arguments" are not eligible since rewriting changes the
            // structure of the function params.
            return false;
        }

        true
    }

    /// Determines if a method call is eligible for rewrite as a global function.
    ///
    /// In order to be eligible for rewrite, the call must:
    ///
    /// - Property is never accessed outside a function call context.
    // port: DevirtualizeMethods#isEligibleCallSite
    #[allow(clippy::if_same_then_else)] // Retain Java control flow.
    fn is_eligible_call_site(
        compiler: &AbstractCompiler,
        access: NodeId,
        definition_site: NodeId,
    ) -> bool {
        let invocation = access.get_parent(compiler).unwrap();
        if !NodeUtil::is_invocation_target(compiler, access) || !invocation.is_call(compiler) {
            // TODO(nickreid): Use the same definition of "a call" as
            // `OptimizeCalls::ReferenceMap::isCallTarget`.
            //
            // Accessing the property in any way besides CALL has issues:
            //   - tear-off: invocations can't be tracked
            //   - as constructor: unsupported rewrite
            //   - as tagged template string: unsupported rewrite
            //   - as optional chaining call: original invocation target may be null/undefined
            // and rewriting creates an unconditional call to a well-defined global function
            return false;
        }

        // We can't rewrite functions called in chunks that do not depend on the defining chunk.
        // This is due to a subtle execution order change introduced by rewriting. Example:
        //
        //     `x.foo().bar()` => `JSCompiler_StaticMethods_bar(x.foo())`
        //
        // Note how `JSCompiler_StaticMethods_bar` will be resolved before `x.foo()` is executed.
        // In the case that `x.foo()` defines `JSCompiler_StaticMethods_bar` (e.g. by dynamically
        // loading the defining chunk) this change in ordering will cause a `ReferenceError`. No
        // error would be thrown by the original code because `bar` would be resolved later.
        //
        // We choose to use chunk ordering to avoid this issue because:
        //   - The other eligibility checks for devirtualization prevent any other dangerous cases
        //     that JSCompiler supports.
        //   - Rewriting all call-sites in a way that preserves exact ordering (e.g. using
        //     `ExpressionDecomposer`) has a significant code-size impact (circa 2018-11-19).

        let chunk_graph = compiler.get_chunk_graph();
        let definition_chunk: Option<JSChunk> = Self::chunk_for_node(compiler, definition_site);
        let call_chunk: Option<JSChunk> = Self::chunk_for_node(compiler, access);
        if definition_chunk == call_chunk {
            // Do nothing.
        } else if call_chunk.is_none() {
            return false;
        } else if !chunk_graph.unwrap().depends_on(
            call_chunk.as_ref().unwrap(),
            definition_chunk.as_ref().unwrap(),
        ) {
            return false;
        }

        true
    }

    /// Given a set of method definitions, verify they are the same.
    // port: DevirtualizeMethods#allDefinitionsEquivalent
    fn all_definitions_equivalent(compiler: &AbstractCompiler, definitions: &[NodeId]) -> bool {
        let Some((&definition, rest)) = definitions.split_first() else {
            return true;
        };
        check_argument!(
            definition.is_function(compiler),
            "%s",
            definition.to_string(compiler)
        );

        // Rust-only (performance divergence): skip comparing `definitions[0]` against itself.
        rest.iter()
            .all(|&d| compiler.are_nodes_equal_for_inlining(d, definition))
    }

    /// Rewrites object method call sites as calls to global functions that take "this" as their
    /// first argument.
    ///
    /// Before: o.foo(a, b, c)
    ///
    /// After: foo(o, a, b, c)
    // port: DevirtualizeMethods#rewriteCall
    fn rewrite_call(
        compiler: &mut AbstractCompiler,
        getprop: NodeId,
        new_method_name: &JsString,
        is_constant_name: bool,
    ) {
        check_argument!(
            getprop.is_get_prop(compiler),
            "%s",
            getprop.to_string(compiler)
        );
        let call = getprop.get_parent(compiler).unwrap();
        check_argument!(call.is_call(compiler), "%s", call.to_string(compiler));
        let receiver = getprop.get_first_child(compiler).unwrap();

        // This rewriting does not exactly preserve order of operations; the newly inserted static
        // method name will be resolved before `receiver` is evaluated. This is known to be safe
        // due to the eligibility checks earlier in the pass.
        //
        // We choose not to do a full-fidelity rewriting (e.g. using `ExpressionDecomposer`)
        // because doing so means extracting `receiver` into a new variable at each call-site.
        // This  has a significant code-size impact (circa 2018-11-19).

        receiver.detach(compiler);
        getprop.replace_with(compiler, receiver);
        let new_receiver = IR::name(compiler, new_method_name.clone())
            .copy_type_from(compiler, getprop)
            .srcref(compiler, getprop);
        if is_constant_name {
            new_receiver.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }
        call.add_child_to_front(compiler, new_receiver);

        if receiver.is_super(compiler) {
            // Case: `super.foo(a, b)` => `foo(this, a, b)`
            receiver.set_token(compiler, Token::THIS);
        }

        call.put_boolean_prop(compiler, Prop::FREE_CALL, true);
        compiler.report_change_to_enclosing_scope(call);
    }

    /// Rewrites method definitions as global functions that take "this" as their first argument.
    ///
    /// Before: a.prototype.b = function(a, b, c) {...}
    ///
    /// After: var b = function(self, a, b, c) {...}
    // port: DevirtualizeMethods#rewriteDefinition
    fn rewrite_definition(
        compiler: &mut AbstractCompiler,
        definition_site: NodeId,
        new_method_name: &JsString,
        is_constant_name: bool,
    ) {
        let function: NodeId;
        let subtree_to_remove: NodeId;
        let name_source: NodeId;

        match definition_site.get_token(compiler) {
            Token::GETPROP => {
                function = definition_site
                    .get_parent(compiler)
                    .unwrap()
                    .get_last_child(compiler)
                    .unwrap();
                name_source = definition_site;
                subtree_to_remove =
                    NodeUtil::get_enclosing_statement(compiler, definition_site).unwrap();
            }
            Token::STRING_KEY | Token::MEMBER_FUNCTION_DEF => {
                function = definition_site.get_last_child(compiler).unwrap();
                name_source = definition_site;
                subtree_to_remove = definition_site;
            }
            _ => panic!("{}", definition_site.to_string(compiler)),
        }

        // Define a new variable after the original declaration.
        let statement = NodeUtil::get_enclosing_statement(compiler, definition_site).unwrap();
        let new_name_node =
            IR::name(compiler, new_method_name.clone()).srcref_if_missing(compiler, name_source);
        let new_var_node =
            IR::var(compiler, new_name_node).srcref_if_missing(compiler, name_source);
        new_var_node.insert_before(compiler, statement);
        if is_constant_name {
            new_name_node.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }

        // Copy the JSDocInfo, if any, from the original declaration
        let original_js_doc = NodeUtil::get_best_jsdoc_info(compiler, definition_site);
        new_var_node.set_jsdoc_info(compiler, original_js_doc);

        // Attach the function to the new variable.
        function.detach(compiler);
        new_name_node.add_child_to_front(compiler, function);

        // Create the `this` param.
        let self_name = new_method_name.concat(&JsString::from("$self"));
        let param_list = function.get_second_child(compiler).unwrap();
        let self_param =
            IR::name(compiler, self_name.clone()).srcref_if_missing(compiler, function);
        param_list.add_child_to_front(compiler, self_param);
        compiler.report_change_to_enclosing_scope(param_list);

        // Eliminate `this`.
        let params = function.get_second_child(compiler).unwrap();
        Self::replace_references_to_this(compiler, params, &self_name); // In default param values.
        let body = function.get_last_child(compiler).unwrap();
        Self::replace_references_to_this(compiler, body, &self_name); // In function body.

        // Clean up dangling AST.
        NodeUtil::delete_node(compiler, subtree_to_remove);
        compiler.report_change_to_enclosing_scope(new_var_node);
    }

    /// Replaces references to "this" with references to name. Do not traverse function
    /// boundaries.
    // port: DevirtualizeMethods#replaceReferencesToThis
    fn replace_references_to_this(compiler: &mut AbstractCompiler, node: NodeId, name: &JsString) {
        if (node.is_function(compiler) && !node.is_arrow_function(compiler))
            || node.is_member_field_def(compiler)
            || NodeUtil::is_class_static_block(compiler, node)
        {
            // Functions (besides arrows), member field defs, and static blocks create a new
            // binding for `this`.
            return;
        }

        if node.is_computed_field_def(compiler) {
            // Computed field keys are evaluated in the enclosing scope, but field initializers
            // create a new binding for `this`.
            if let Some(key) = node.get_first_child(compiler) {
                if key.is_this(compiler) {
                    let new_name = IR::name(compiler, name.clone())
                        .srcref(compiler, key)
                        .copy_type_from(compiler, key);
                    key.replace_with(compiler, new_name);
                    compiler.report_change_to_enclosing_scope(new_name);
                } else {
                    Self::replace_references_to_this(compiler, key, name);
                }
            }
            return;
        }

        let mut child = node.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            if c.is_this(compiler) {
                let new_name = IR::name(compiler, name.clone())
                    .srcref(compiler, c)
                    .copy_type_from(compiler, c);
                c.replace_with(compiler, new_name);
                compiler.report_change_to_enclosing_scope(new_name);
            } else {
                Self::replace_references_to_this(compiler, c, name);
            }
            child = next;
        }
    }

    // port: DevirtualizeMethods#chunkForNode
    fn chunk_for_node(compiler: &AbstractCompiler, node: NodeId) -> Option<JSChunk> {
        let script = NodeUtil::get_enclosing_script(compiler, node).unwrap();
        let input = compiler
            .get_input(&script.get_input_id(compiler).unwrap())
            .unwrap();
        input.get_chunk()
    }

    // port: DevirtualizeMethods#rewrittenMethodNameOf
    fn rewritten_method_name_of(original_method_name: &JsString) -> JsString {
        JsString::from("JSCompiler_StaticMethods_").concat(original_method_name)
    }

    /// Returns `true` iff a node may change the variable bindings of its subtree or cause that
    /// subtree to be executed not exactly once.
    ///
    /// This method does not include CLASS because CLASS does not always create a new binding and
    /// it is important for the success of this optimization to consider class methods.
    ///
    /// See localNameIsDeclaredByClass.
    // port: DevirtualizeMethods#isScopingOrBranchingConstruct
    fn is_scoping_or_branching_construct(ast: &Ast, node: NodeId) -> bool {
        NodeUtil::is_control_structure(ast, node) // Branching.
            || node.is_and(ast) // Branching.
            || node.is_or(ast) // Branching.
            || node.is_function(ast) // Branching & scoping.
            || node.is_block(ast) // Scoping.
    }

    /// Returns `true` iff a CLASS subtree declares a name local to the class body.
    ///
    /// Example:
    ///
    /// ```text
    /// const Foo = class Bar {
    ///   qux() { return Bar; }
    /// }
    /// ```
    // port: DevirtualizeMethods#localNameIsDeclaredByClass
    fn local_name_is_declared_by_class(ast: &Ast, clazz: NodeId) -> bool {
        check_argument!(clazz.is_class(ast), "%s", clazz.to_string(ast));

        if clazz.get_first_child(ast).unwrap().is_empty(ast) {
            return false; // There must be a name.
        } else if NodeUtil::is_statement(ast, clazz) {
            return false; // The name must be local.
        }

        true
    }
    /// Rust-only (performance divergence): read-only `&Ast` eligibility check for one property
    /// entry, matching `process_reference_list` while avoiding `IndexMap` allocations, redundant
    /// self-equality checks, triple body walks, and repeated `chunk_for_node` walks.
    fn screen_reference_list_readonly(
        env: &DevirtScreenEnv<'_>,
        name: &JsString,
        sites: &[NodeId],
        def_sites: &mut Vec<NodeId>,
        functions: &mut Vec<NodeId>,
        call_sites: &mut Vec<NodeId>,
    ) -> Option<(NodeId, Vec<NodeId>)> {
        let ast = env.ast;
        if sites.len() < 2 {
            return None;
        }
        // Quick check before allocating/scanning definition functions: exported names are never
        // eligible definition sites (every site in `prop_references` that produces a definition
        // function has a supported token).
        if env.coding_convention.is_exported(name, /* local= */ false) {
            return None;
        }

        def_sites.clear();
        functions.clear();
        call_sites.clear();
        for &site in sites {
            let before = functions.len();
            ReferenceMap::push_definition_function_nodes_for_ast(ast, site, functions);
            if functions.len() > before {
                def_sites.push(site);
            } else {
                call_sites.push(site);
            }
        }
        if def_sites.is_empty() || call_sites.is_empty() {
            return None;
        }

        let canonical_definition_site = def_sites[0];

        // 1. Eligible definition sites
        for &s in def_sites.iter() {
            if !Self::is_eligible_definition_site_readonly(env, s) {
                return None;
            }
        }

        // 2. Eligible definition functions
        for &f in functions.iter() {
            if !Self::is_eligible_definition_function_fast(ast, f) {
                return None;
            }
        }

        // 3. Eligible call sites (precompute `definition_chunk` once outside the loop)
        let mut def_chunk_cached: Option<Option<JSChunk>> = None;
        for &c in call_sites.iter() {
            let invocation = c.get_parent(ast).unwrap();
            if !NodeUtil::is_invocation_target(ast, c) || !invocation.is_call(ast) {
                return None;
            }
            if env.all_scripts_same_some_chunk {
                continue;
            }
            let def_chunk = def_chunk_cached.get_or_insert_with(|| {
                let script =
                    NodeUtil::get_enclosing_script(ast, canonical_definition_site).unwrap();
                env.script_chunks.get(&script).cloned().flatten()
            });
            // If every script has a chunk and the definition lives in a chunk that every other
            // script's chunk depends on, every call site satisfies chunk ordering.
            if env.all_scripts_have_chunk
                && env.universal_dep_chunk.is_some()
                && def_chunk.as_ref() == env.universal_dep_chunk
            {
                continue;
            }
            let call_script = NodeUtil::get_enclosing_script(ast, c).unwrap();
            let call_chunk = env.script_chunks.get(&call_script).and_then(|c| c.as_ref());
            if def_chunk.as_ref() != call_chunk
                && (call_chunk.is_none()
                    || !env
                        .chunk_graph
                        .unwrap()
                        .depends_on(call_chunk.unwrap(), def_chunk.as_ref().unwrap()))
            {
                return None;
            }
        }

        // 4. All definitions equivalent (skip comparing `functions[0]` against itself)
        if functions.len() > 1 {
            let first = functions[0];
            for &d in &functions[1..] {
                let eq = if env.use_typed_eq {
                    d.is_equivalent_to_typed(ast, first)
                } else {
                    d.is_equivalent_to(ast, first)
                };
                if !eq {
                    return None;
                }
            }
        }

        Some((canonical_definition_site, call_sites.clone()))
    }

    fn is_eligible_definition_site_readonly(
        env: &DevirtScreenEnv<'_>,
        definition_site: NodeId,
    ) -> bool {
        let ast = env.ast;
        match definition_site.get_token(ast) {
            Token::GETPROP
            | Token::MEMBER_FUNCTION_DEF
            | Token::STRING_KEY
            | Token::MEMBER_FIELD_DEF => {}
            _ => panic!("{}", definition_site.to_string(ast)),
        }
        if definition_site.is_private_identifier(ast) {
            return false;
        }
        let Some(parent) = definition_site.get_parent(ast) else {
            return false;
        };
        let Some(grandparent) = parent.get_parent(ast) else {
            return false;
        };
        match definition_site.get_token(ast) {
            Token::MEMBER_FUNCTION_DEF => {
                if NodeUtil::is_es6_constructor_member_function_def(ast, definition_site) {
                    return false;
                }
                if parent.is_object_lit(ast) {
                    return Self::is_prototype_object_lit_ast(ast, parent);
                }
                true
            }
            Token::GETPROP => {
                if !definition_site.is_first_child_of(ast, Some(parent))
                    || !NodeUtil::is_expr_assign(ast, grandparent)
                    || !parent.get_last_child(ast).unwrap().is_function(ast)
                {
                    return false;
                }
                if NodeUtil::is_prototype_property(ast, definition_site) {
                    return true;
                }
                let receiver = definition_site.get_first_child(ast).unwrap();
                receiver
                    .get_qualified_name(ast)
                    .is_some_and(|q| env.ctor_or_interface_globals.contains(&q))
            }
            Token::STRING_KEY => {
                check_argument!(parent.is_object_lit(ast), "%s", parent.to_string(ast));
                Self::is_prototype_object_lit_ast(ast, parent)
                    && definition_site
                        .get_first_child(ast)
                        .unwrap()
                        .is_function(ast)
            }
            _ => false,
        }
    }

    fn is_prototype_object_lit_ast(ast: &Ast, object_lit: NodeId) -> bool {
        check_argument!(
            object_lit.is_object_lit(ast),
            "%s",
            object_lit.to_string(ast)
        );
        let parent = object_lit.get_parent(ast).unwrap();
        object_lit.is_second_child_of(ast, Some(parent))
            && NodeUtil::is_prototype_assignment(ast, parent.get_first_child(ast).unwrap())
    }

    fn is_eligible_definition_function_fast(ast: &Ast, definition_function: NodeId) -> bool {
        check_argument!(
            definition_function.is_function(ast),
            "%s",
            definition_function.to_string(ast)
        );
        if definition_function.is_arrow_function(ast) {
            return false;
        }
        let mut ancestor = definition_function.get_parent(ast);
        while let Some(a) = ancestor {
            if Self::is_scoping_or_branching_construct(ast, a) {
                return false;
            }
            if a.is_class(ast) && Self::local_name_is_declared_by_class(ast, a) {
                return false;
            }
            ancestor = a.get_parent(ast);
        }
        !function_has_disqualifying_body(ast, definition_function)
    }

    fn apply_devirtualization(
        compiler: &mut AbstractCompiler,
        name: &JsString,
        canonical_definition_site: NodeId,
        call_sites: &[NodeId],
    ) {
        let devirtualized_name = Self::rewritten_method_name_of(name);
        let best_js_doc = NodeUtil::get_best_jsdoc_info(compiler, canonical_definition_site);
        let is_constant_name = best_js_doc.is_some_and(|info| info.is_constant());

        for &call_site in call_sites {
            Self::rewrite_call(compiler, call_site, &devirtualized_name, is_constant_name);
        }
        Self::rewrite_definition(
            compiler,
            canonical_definition_site,
            &devirtualized_name,
            is_constant_name,
        );
    }
}

impl CallGraphCompilerPass for DevirtualizeMethods {
    // port: DevirtualizeMethods#process
    fn process(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        ref_map: &mut ReferenceMap,
    ) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        check_state!(!self.ref_map, "`process` should only be called once.");

        self.ref_map = true;
        let ref_map: &ReferenceMap = ref_map;

        let mode = *DEVIRT_PARALLEL_MODE;
        if mode == DevirtParallelMode::Off {
            for (key, value) in ref_map.get_prop_references() {
                self.process_reference_list(compiler, ref_map, key, value);
            }
            return;
        }

        let prop_map = ref_map.get_prop_references();
        let total = prop_map.len();
        if total == 0 {
            return;
        }

        // Precompute global class/ctor/interface names once so workers need only `&Ast`.
        let mut ctor_or_interface_globals: LookupSet<JsString> = LookupSet::default();
        if let Some(global_scope) = ref_map.get_global_scope() {
            for var in global_scope.get_var_iterable(compiler) {
                if var.is_class(compiler)
                    || var
                        .get_jsdoc_info(compiler)
                        .is_some_and(|j| j.is_constructor_or_interface())
                {
                    ctor_or_interface_globals.insert(var.get_name(compiler));
                }
            }
        }

        // Precompute `script -> Option<JSChunk>` once instead of walking/looking up per call site.
        let mut script_chunks: LookupMap<NodeId, Option<JSChunk>> = LookupMap::default();
        let mut distinct_chunks: Vec<JSChunk> = Vec::new();
        let mut first_chunk: Option<Option<JSChunk>> = None;
        let mut all_same = true;
        let mut all_some = true;
        let mut record_script = |script: NodeId| {
            let ch = script
                .get_input_id(compiler)
                .and_then(|id| compiler.get_input(&id))
                .and_then(|input| input.get_chunk());
            if let Some(ref c) = ch {
                if !distinct_chunks.contains(c) {
                    distinct_chunks.push(c.clone());
                }
            } else {
                all_some = false;
            }
            match &first_chunk {
                None => first_chunk = Some(ch.clone()),
                Some(fc) if fc != &ch => all_same = false,
                _ => {}
            }
            script_chunks.insert(script, ch);
        };
        for tree in [externs, root] {
            if tree.is_root(compiler) {
                let mut child = tree.get_first_child(compiler);
                while let Some(c) = child {
                    if c.is_script(compiler) {
                        record_script(c);
                    }
                    child = c.get_next(compiler);
                }
            } else if tree.is_script(compiler) {
                record_script(tree);
            }
        }
        let all_scripts_same_some_chunk = all_same && all_some && first_chunk.is_some();
        let chunk_graph = compiler.get_chunk_graph();
        let universal_dep_chunk: Option<JSChunk> = if !all_scripts_same_some_chunk
            && all_some
            && let Some(cg) = chunk_graph
        {
            distinct_chunks
                .iter()
                .find(|cand| {
                    distinct_chunks
                        .iter()
                        .all(|other| other == *cand || cg.depends_on(other, cand))
                })
                .cloned()
        } else {
            None
        };
        let use_typed_eq = compiler.get_options().should_ambiguate_properties()
            || compiler.get_options().should_disambiguate_properties();

        let root_chars = root_source_chars(&compiler.ast, root);
        let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS == ParallelAnalysisMode::Off
            || total < 2
        {
            1
        } else if mode == DevirtParallelMode::Verify {
            parallel_thread_count(total, 1, 8).max(2)
        } else {
            parallel_thread_count_for_chars(total, 1024, root_chars, 500_000, 8)
        };

        let candidates: Vec<DevirtCandidate> = {
            let env = DevirtScreenEnv {
                ast: &compiler.ast,
                coding_convention: compiler.get_coding_convention(),
                ctor_or_interface_globals: &ctor_or_interface_globals,
                chunk_graph,
                script_chunks: &script_chunks,
                all_scripts_same_some_chunk,
                all_scripts_have_chunk: all_some,
                universal_dep_chunk: universal_dep_chunk.as_ref(),
                use_typed_eq,
            };
            if threads < 2 {
                let mut def_sites = Vec::with_capacity(4);
                let mut functions = Vec::with_capacity(4);
                let mut call_sites = Vec::with_capacity(8);
                let mut out = Vec::new();
                for (prop_idx, (name, sites)) in prop_map.iter().enumerate() {
                    if let Some((canonical_definition_site, calls)) =
                        Self::screen_reference_list_readonly(
                            &env,
                            name,
                            sites,
                            &mut def_sites,
                            &mut functions,
                            &mut call_sites,
                        )
                    {
                        out.push(DevirtCandidate {
                            prop_idx,
                            canonical_definition_site,
                            call_sites: calls,
                        });
                    }
                }
                out
            } else {
                let chunk_size = (total / (threads * 8)).clamp(32, 256);
                let mut ranges: Vec<(usize, usize)> =
                    Vec::with_capacity(total.div_ceil(chunk_size));
                let mut s = 0;
                while s < total {
                    let e = (s + chunk_size).min(total);
                    ranges.push((s, e));
                    s = e;
                }
                let mut chunk_hits: Vec<Vec<DevirtCandidate>> =
                    (0..ranges.len()).map(|_| Vec::new()).collect();
                let env_ref = &env;
                let batches =
                    run_scoped_indexed("closure-devirt", threads, &ranges, |_, &(start, end)| {
                        let mut def_sites = Vec::with_capacity(4);
                        let mut functions = Vec::with_capacity(4);
                        let mut call_sites = Vec::with_capacity(8);
                        let mut hits = Vec::new();
                        for prop_idx in start..end {
                            let (name, sites) = prop_map.get_index(prop_idx).unwrap();
                            if let Some((canonical_definition_site, calls)) =
                                Self::screen_reference_list_readonly(
                                    env_ref,
                                    name,
                                    sites,
                                    &mut def_sites,
                                    &mut functions,
                                    &mut call_sites,
                                )
                            {
                                hits.push(DevirtCandidate {
                                    prop_idx,
                                    canonical_definition_site,
                                    call_sites: calls,
                                });
                            }
                        }
                        (!hits.is_empty()).then_some(hits)
                    });
                for batch in batches {
                    for (r_idx, hits) in batch {
                        chunk_hits[r_idx] = hits;
                    }
                }
                let mut out = Vec::new();
                for hits in chunk_hits {
                    out.extend(hits);
                }
                out
            }
        };

        if mode == DevirtParallelMode::Verify {
            // Verify every single property decision against the exact serial check before mutating.
            let mut expected: Vec<(usize, NodeId, Vec<NodeId>)> = Vec::new();
            for (prop_idx, (name, sites)) in prop_map.iter().enumerate() {
                let functions_by_site = ReferenceMap::get_function_nodes(compiler, sites);
                if functions_by_site.is_empty() {
                    continue;
                }
                let canonical = *functions_by_site.keys().next().unwrap();
                let calls: Vec<NodeId> = sites
                    .iter()
                    .copied()
                    .filter(|s| !functions_by_site.contains_key(s))
                    .collect();
                if calls.is_empty() {
                    continue;
                }
                let fns: Vec<NodeId> = functions_by_site.values().flatten().copied().collect();
                if !functions_by_site
                    .keys()
                    .all(|&s| self.is_eligible_definition_site(compiler, ref_map, name, s))
                {
                    continue;
                }
                if !fns
                    .iter()
                    .all(|&f| Self::is_eligible_definition_function(compiler, f))
                {
                    continue;
                }
                if !calls
                    .iter()
                    .all(|&c| Self::is_eligible_call_site(compiler, c, canonical))
                {
                    continue;
                }
                if !Self::all_definitions_equivalent(compiler, &fns) {
                    continue;
                }
                expected.push((prop_idx, canonical, calls));
            }
            let got: Vec<(usize, NodeId, Vec<NodeId>)> = candidates
                .iter()
                .map(|c| {
                    (
                        c.prop_idx,
                        c.canonical_definition_site,
                        c.call_sites.clone(),
                    )
                })
                .collect();
            assert_eq!(
                got, expected,
                "CLOSURE_RS_DEVIRTUALIZE_PARALLEL=verify: candidate mismatch"
            );
        }

        for cand in candidates {
            let (name, _) = prop_map.get_index(cand.prop_idx).unwrap();
            Self::apply_devirtualization(
                compiler,
                name,
                cand.canonical_definition_site,
                &cand.call_sites,
            );
        }
    }
}
