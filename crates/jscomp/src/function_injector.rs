/*
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/FunctionInjector.java.

//! Port of `com.google.javascript.jscomp.FunctionInjector`.
//!
//! A set of utility functions that replaces CALL with a specified FUNCTION body, replacing and
//! aliasing function parameters as necessary.
use crate::{
    abstract_compiler::AbstractCompiler,
    closure_coding_convention::ClosureCodingConvention,
    coding_convention::CodingConvention,
    expression_decomposer::DecompositionType,
    expression_decomposer::ExpressionDecomposer,
    function_argument_injector::{FunctionArgumentInjector, ParamArgPair, THIS_MARKER},
    function_to_block_mutator::FunctionToBlockMutator,
    inline_cost_estimator::{self, InlineCostEstimator},
    js_chunk::JSChunk,
    make_declared_names_unique::ContextualRenamer,
    node_util::{MatchDeclaration, MatchShallowStatement, NodeUtil},
    scope::Scope,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap};
use closure_rhino::{
    check_argument, check_state,
    ir::IR,
    js_string::JsString,
    jsdoc_info::Builder as JSDocInfoBuilder,
    node::{Ast, NodeId, Prop, TokenSet},
    token::Token,
};
use std::{
    rc::Rc,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicI32, Ordering},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FastBlockInlineMode {
    Off,
    On,
    Verify,
}

/// Rust-only (performance divergence): `CLOSURE_RS_FAST_BLOCK_INLINE=off` always uses
/// `FunctionToBlockMutator::mutate`; `=verify` runs both the direct block mutator and
/// `FunctionToBlockMutator::mutate` on simple functions and asserts identical AST structure,
/// props, JSDoc, and supplier call counts.
static FAST_BLOCK_INLINE_MODE: LazyLock<FastBlockInlineMode> = LazyLock::new(
    || match std::env::var("CLOSURE_RS_FAST_BLOCK_INLINE").as_deref() {
        Ok("off") => FastBlockInlineMode::Off,
        Ok("verify") => FastBlockInlineMode::Verify,
        _ => FastBlockInlineMode::On,
    },
);

static THIS_MARKER_JS: LazyLock<JsString> = LazyLock::new(|| JsString::from(THIS_MARKER));
static UNIQUE_SEP_JS: LazyLock<JsString> =
    LazyLock::new(|| JsString::from(ContextualRenamer::UNIQUE_ID_SEPARATOR));
static INLINE_PREFIX_JS: LazyLock<JsString> = LazyLock::new(|| JsString::from("inline_"));
static JSCOMPILER_PREFIX_JS: LazyLock<JsString> = LazyLock::new(|| JsString::from("JSCompiler_"));

/// Java's `NO_FUNCTIONS` / `MULTIPLE_FUNCTIONS` sentinel FUNCTION nodes (static, shared by every
/// compilation) are the two sentinel variants here; `One` holds the single inner function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InnerFunction {
    /// Sentinel value indicating that the key contains no functions.
    NoFunctions,
    /// Sentinel value indicating that the key contains multiple distinct functions.
    MultipleFunctions,
    One(NodeId),
}

pub struct FunctionInjector {
    allow_decomposition: bool,
    known_constant_functions: IndexSet<JsString>,
    assume_strict_this: bool,
    safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
    throwaway_name_supplier: Arc<dyn Fn() -> String + Send + Sync>,
    function_argument_injector: Rc<FunctionArgumentInjector>,

    /// Cache of function node to whether it deeply contains an `eval` call.
    references_eval_cache: IndexMap<NodeId, bool>,

    /// Cache of function node to any inner function.
    inner_function_cache: IndexMap<NodeId, InnerFunction>,

    /// Rust-only: how often an expression decomposer was made (`decomposer_uses`).
    decomposer_uses: std::sync::atomic::AtomicU64,

    /// Rust-only (performance divergence): while set, the side-effected reads of every
    /// decomposer `classify_call_site` makes (`ExpressionDecomposer::start_logging_side_effected_reads`),
    /// in order, and how many decomposers were made with the log on (see
    /// `start_logging_decomposer_reads`).
    decomposer_reads: std::cell::RefCell<Option<Vec<(NodeId, bool)>>>,
    logged_decomposer_uses: std::sync::atomic::AtomicU64,

    /// Rust-only (performance divergence): reusable `ExpressionDecomposer` instances so
    /// `classify_call_site` and `CallSiteType::prepare` do not clone `known_constant_functions`
    /// and construct a fresh `AstFactory` / `Workaround` set on every call site. Two slots keep
    /// logging vs non-logging decomposers cleanly separated, and both are cleared when
    /// `set_known_constant_functions` populates the set.
    cached_decomposer: std::cell::RefCell<Option<ExpressionDecomposer>>,
    cached_logging_decomposer: std::cell::RefCell<Option<ExpressionDecomposer>>,
}

impl FunctionInjector {
    // port: FunctionInjector#FunctionInjector
    fn new(builder: Builder) -> Self {
        let next_id = AtomicI32::new(0);
        Self {
            safe_name_id_supplier: builder.safe_name_id_supplier.unwrap(),
            assume_strict_this: builder.assume_strict_this,
            allow_decomposition: builder.allow_decomposition,
            function_argument_injector: builder.function_argument_injector.unwrap(),
            known_constant_functions: IndexSet::<_>::default(),
            // port: FunctionInjector.<anonymous>#get (throwawayNameSupplier)
            throwaway_name_supplier: Arc::new(move || {
                next_id.fetch_add(1, Ordering::SeqCst).to_string()
            }),
            references_eval_cache: IndexMap::<_, _>::default(),
            inner_function_cache: IndexMap::<_, _>::default(),
            decomposer_uses: std::sync::atomic::AtomicU64::new(0),
            decomposer_reads: std::cell::RefCell::new(None),
            logged_decomposer_uses: std::sync::atomic::AtomicU64::new(0),
            cached_decomposer: std::cell::RefCell::new(None),
            cached_logging_decomposer: std::cell::RefCell::new(None),
        }
    }
}

pub struct Builder {
    safe_name_id_supplier: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    assume_strict_this: bool,
    allow_decomposition: bool,
    function_argument_injector: Option<Rc<FunctionArgumentInjector>>,
}

impl Builder {
    // port: FunctionInjector.Builder#Builder
    pub fn new(_compiler: &AbstractCompiler) -> Self {
        Self {
            safe_name_id_supplier: None,
            assume_strict_this: true,
            allow_decomposition: true,
            function_argument_injector: None,
        }
    }

    /// Provide the name supplier to use for injection.
    ///
    /// If this method is not called, `compiler.getUniqueNameIdSupplier()` will be used.
    // port: FunctionInjector.Builder#safeNameIdSupplier
    pub fn safe_name_id_supplier(
        mut self,
        safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        self.safe_name_id_supplier = Some(safe_name_id_supplier);
        self
    }

    /// Allow decomposition of expressions.
    ///
    /// Default is `true`.
    // port: FunctionInjector.Builder#allowDecomposition
    pub fn allow_decomposition(mut self, allow_decomposition: bool) -> Self {
        self.allow_decomposition = allow_decomposition;
        self
    }

    // port: FunctionInjector.Builder#assumeStrictThis
    pub fn assume_strict_this(mut self, assume_strict_this: bool) -> Self {
        self.assume_strict_this = assume_strict_this;
        self
    }

    /// Specify the `FunctionArgumentInjector` to be used.
    ///
    /// Default is for the builder to create this. This method exists for testing purposes.
    // port: FunctionInjector.Builder#functionArgumentInjector
    pub fn function_argument_injector(
        mut self,
        function_argument_injector: Rc<FunctionArgumentInjector>,
    ) -> Self {
        self.function_argument_injector = Some(function_argument_injector);
        self
    }

    // port: FunctionInjector.Builder#build
    pub fn build(mut self, compiler: &AbstractCompiler) -> FunctionInjector {
        if self.safe_name_id_supplier.is_none() {
            self.safe_name_id_supplier = Some(compiler.get_unique_name_id_supplier());
        }
        if self.function_argument_injector.is_none() {
            self.function_argument_injector = Some(Rc::new(FunctionArgumentInjector::new(
                compiler.get_ast_analyzer(),
            )));
        }
        FunctionInjector::new(self)
    }
}

/// The type of inlining to perform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InliningMode {
    /// Directly replace the call expression. Only functions of meeting strict preconditions can
    /// be inlined.
    DIRECT,

    /// Replaces the call expression with a block of statements. Conditions on the function are
    /// looser in mode, but stricter on the call site.
    BLOCK,
}

/// Holds a reference to the call node of a function call
#[derive(Clone)]
pub struct Reference {
    pub call_node: NodeId,
    pub scope: Scope,
    pub chunk: Option<JSChunk>,
    pub mode: InliningMode,
}

impl Reference {
    // port: FunctionInjector.Reference#Reference
    pub fn new(
        call_node: NodeId,
        scope: Scope,
        chunk: Option<JSChunk>,
        mode: InliningMode,
    ) -> Self {
        Self {
            call_node,
            scope,
            chunk,
            mode,
        }
    }

    // port: FunctionInjector.Reference#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        format!("Reference @ {}", self.call_node.to_string(ast))
    }
}

/// In order to estimate the cost of lining, we make the assumption that Identifiers are reduced
/// 2 characters. For the call arguments, the important thing is that the cost is assumed to be
/// the same in the call and the function, so the actual length doesn't matter in most cases.
const NAME_COST_ESTIMATE: i32 = inline_cost_estimator::ESTIMATED_IDENTIFIER_COST;

/// The cost of a argument separator (a comma).
const COMMA_COST: i32 = 1;

/// The cost of the parentheses needed to make a call.
const PAREN_COST: i32 = 2;

/// Supported call site types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallSiteType {
    /// Used for a call site for which there does not exist a method to inline it.
    UNSUPPORTED,

    /// A call as a statement. For example: "foo();". EXPR_RESULT CALL
    SIMPLE_CALL,

    /// An assignment, where the result of the call is assigned to a simple name. For example:
    /// "a = foo();". EXPR_RESULT NAME A CALL FOO
    SIMPLE_ASSIGNMENT,

    /// An var declaration and initialization, where the result of the call is assigned to the
    /// declared name name. For example: "var a = foo();". VAR NAME A CALL FOO
    VAR_DECL_SIMPLE_ASSIGNMENT,

    /// An arbitrary expression, the root of which is a EXPR_RESULT, IF, RETURN, SWITCH or VAR.
    /// The call must be the first side-effect in the expression.
    ///
    /// Examples include: "if (foo()) {..." "return foo();" "var a = 1 + foo();" "a = 1 + foo()"
    /// "foo() ? 1:0" "foo() && x"
    EXPRESSION,

    /// An arbitrary expression, the root of which is a EXPR_RESULT, IF, RETURN, SWITCH or VAR.
    /// Where the call is not the first side-effect in the expression.
    DECOMPOSABLE_EXPRESSION,
}

impl CallSiteType {
    // port: FunctionInjector.CallSiteType#prepare
    fn prepare(
        self,
        injector: &FunctionInjector,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
    ) {
        match self {
            // port: FunctionInjector.CallSiteType.UNSUPPORTED#prepare
            CallSiteType::UNSUPPORTED => {
                panic!("unexpected: {}", r#ref.to_string(compiler));
            }
            // port: FunctionInjector.CallSiteType.SIMPLE_CALL#prepare
            CallSiteType::SIMPLE_CALL => {
                // Nothing to do.
            }
            // port: FunctionInjector.CallSiteType.SIMPLE_ASSIGNMENT#prepare
            CallSiteType::SIMPLE_ASSIGNMENT => {
                // Nothing to do.
            }
            // port: FunctionInjector.CallSiteType.VAR_DECL_SIMPLE_ASSIGNMENT#prepare
            CallSiteType::VAR_DECL_SIMPLE_ASSIGNMENT => {
                // Nothing to do.
            }
            // port: FunctionInjector.CallSiteType.EXPRESSION#prepare
            CallSiteType::EXPRESSION => {
                let call_node = r#ref.call_node;
                injector.with_decomposer(compiler, r#ref.scope, false, |decomposer, compiler| {
                    decomposer.move_expression(compiler, call_node);
                });

                // Reclassify after move
                let call_site_type = injector.classify_call_site(compiler, r#ref);
                check_state!(self != call_site_type);
                call_site_type.prepare(injector, compiler, r#ref);
            }
            // port: FunctionInjector.CallSiteType.DECOMPOSABLE_EXPRESSION#prepare
            CallSiteType::DECOMPOSABLE_EXPRESSION => {
                let call_node = r#ref.call_node;
                injector.with_decomposer(compiler, r#ref.scope, false, |decomposer, compiler| {
                    decomposer.maybe_expose_expression(compiler, call_node);
                });

                // Reclassify after decomposition
                let call_site_type = injector.classify_call_site(compiler, r#ref);
                check_state!(self != call_site_type);
                call_site_type.prepare(injector, compiler, r#ref);
            }
        }
    }
}

/// Rust-only (performance divergence): what the rest of `inliningLowersCost` reads besides the
/// function's subtree, once the references and the chunk graph have been looked at
/// (`FunctionInjector::cost_query`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CostQuery {
    fn_node: NodeId,
    reference_count: i32,
    references_using_direct_inlining: i32,
    references_using_block_inlining: i32,
    alias_count: i32,
    is_removable: bool,
    references_this: bool,
}

impl CostQuery {
    pub(crate) fn fn_node(&self) -> NodeId {
        self.fn_node
    }

    /// The rest of `inliningLowersCost`: it reads only the function's subtree.
    // port: FunctionInjector#inliningLowersCost
    pub(crate) fn lowers_cost(&self, ast: &Ast) -> bool {
        let call_cost =
            FunctionInjector::estimate_call_cost(ast, self.fn_node, self.references_this);
        let overall_call_cost = call_cost * self.reference_count;

        let cost_delta_direct = FunctionInjector::inline_cost_delta_for_aliases(
            ast,
            self.fn_node,
            self.alias_count,
            InliningMode::DIRECT,
        );
        let cost_delta_block = FunctionInjector::inline_cost_delta_for_aliases(
            ast,
            self.fn_node,
            self.alias_count,
            InliningMode::BLOCK,
        );

        FunctionInjector::does_lower_cost(
            ast,
            self.fn_node,
            overall_call_cost,
            self.references_using_direct_inlining,
            cost_delta_direct,
            self.references_using_block_inlining,
            cost_delta_block,
            self.is_removable,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanInlineResult {
    YES,
    AFTER_PREPARATION,
    NO,
}

impl FunctionInjector {
    /// Returns whether the function node meets the minimum requirements for inlining.
    ///
    /// `fn_name` is the name of this function. This either the name of the variable to which the
    /// function is assigned or the name from the FUNCTION node. `fn_node` is the FUNCTION node of
    /// the function to inspect.
    // port: FunctionInjector#doesFunctionMeetMinimumRequirements
    pub fn does_function_meet_minimum_requirements(
        &self,
        ast: &Ast,
        fn_name: &JsString,
        fn_node: NodeId,
    ) -> bool {
        Self::function_meets_minimum_requirements(ast, fn_name, fn_node)
    }

    /// The body of `doesFunctionMeetMinimumRequirements`, which reads no injector state
    /// (Rust-only: callable from worker threads, see `InlineFunctions::prefill_function_facts`).
    pub(crate) fn function_meets_minimum_requirements(
        ast: &Ast,
        fn_name: &JsString,
        fn_node: NodeId,
    ) -> bool {
        let block = NodeUtil::get_function_body(ast, fn_node);

        // Basic restrictions on functions that can be inlined:
        // 1) It contains a reference to itself.
        // 2) It uses its parameters indirectly using "arguments" (it isn't
        //    handled yet.
        // 3) It references "eval". Inline a function containing eval can have
        //    large performance implications.

        let fn_recursion_name = fn_node.get_first_child(ast).unwrap().get_string_ref(ast);
        let check_fn_name = !fn_name.is_empty();
        let check_rec_name = !fn_recursion_name.is_empty() && fn_recursion_name != fn_name;

        // Rust-only (performance divergence): single direct AST walk checking `arguments` (outside
        // nested non-arrow functions), `eval`, recursion names, `super`, and `new.target` with
        // zero `JsString` cloning and leaf short-circuiting.
        struct MinReqCheck<'a> {
            ast: &'a Ast,
            fn_name: &'a JsString,
            check_fn_name: bool,
            fn_recursion_name: &'a JsString,
            check_rec_name: bool,
            eval_js: &'a JsString,
            args_js: &'a JsString,
        }
        impl MinReqCheck<'_> {
            fn blocks(&self, n: NodeId, in_nested_non_arrow: bool) -> bool {
                static LOOKED_AT: TokenSet = TokenSet::of(&[
                    Token::SUPER,
                    Token::NEW_TARGET,
                    Token::NAME,
                    Token::FUNCTION,
                ]);
                let ast = self.ast;
                let mut blocked = false;
                n.skim_subtree(ast, &LOOKED_AT, |n, token| {
                    if blocked {
                        return false;
                    }
                    match token {
                        Token::NAME => {
                            let s = n.get_string_ref(ast);
                            blocked = (!in_nested_non_arrow && s == self.args_js)
                                || s == self.eval_js
                                || (self.check_fn_name && s == self.fn_name)
                                || (self.check_rec_name && s == self.fn_recursion_name);
                        }
                        Token::FUNCTION => {
                            if !in_nested_non_arrow && !n.is_arrow_function(ast) {
                                blocked = self.blocks(n, true);
                                return false;
                            }
                        }
                        // `super` and `new.target`.
                        _ => blocked = true,
                    }
                    !blocked
                });
                blocked
            }
        }

        let check = MinReqCheck {
            ast,
            fn_name,
            check_fn_name,
            fn_recursion_name,
            check_rec_name,
            eval_js: eval_interned_js(),
            args_js: arguments_interned_js(),
        };
        !check.blocks(block, false)
    }

    /// Returns whether the inlining can occur.
    ///
    /// `need_aliases` is a set of function parameter names that can not be used without
    /// aliasing (returned by getUnsafeParameterNames()), `references_this` whether fnNode
    /// contains references to its this object and `contains_closures` whether fnNode contains
    /// inner functions or non-static class field initializers.
    // port: FunctionInjector#canInlineReferenceToFunction
    pub fn can_inline_reference_to_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_node: NodeId,
        need_aliases: &IndexSet<JsString>,
        references_this: bool,
        contains_closures: bool,
    ) -> CanInlineResult {
        // TODO(johnlenz): This function takes too many parameter, without
        // context.  Modify the API to take a structure describing the function.

        // Allow direct function calls or "fn.call" style calls.
        let call_node = r#ref.call_node;
        if !self.is_supported_call_type(compiler, call_node, fn_node) {
            return CanInlineResult::NO;
        }

        if Self::has_spread_call_argument(compiler, call_node) {
            return CanInlineResult::NO;
        }

        // Limit where functions that contain functions can be inline.  Introducing
        // an inner function into another function can capture a variable and cause
        // a memory leak.  This isn't a problem in the global scope as those values
        // last until explicitly cleared.
        if contains_closures {
            if !r#ref.scope.is_global(compiler) {
                // TODO(johnlenz): Allow inlining into any scope without local names or inner
                // functions.
                return CanInlineResult::NO;
            } else if NodeUtil::is_within_loop(compiler, call_node) {
                // An inner closure maybe relying on a local value holding a value for a
                // single iteration through a loop.
                return CanInlineResult::NO;
            }
        }

        // TODO(johnlenz): Add support for 'apply'
        if references_this && !NodeUtil::is_function_object_call(compiler, call_node) {
            // TODO(johnlenz): Allow 'this' references to be replaced with a
            // global 'this' object.
            return CanInlineResult::NO;
        }

        if r#ref.mode == InliningMode::DIRECT {
            self.can_inline_reference_directly(compiler, r#ref, fn_node, need_aliases)
        } else {
            self.can_inline_reference_as_statement_block(compiler, r#ref, fn_node, need_aliases)
        }
    }

    /// Only ".call" calls and direct calls to functions are supported.
    ///
    /// Returns whether the call is of a type that is supported.
    // port: FunctionInjector#isSupportedCallType
    fn is_supported_call_type(&self, ast: &Ast, call_node: NodeId, fn_node: NodeId) -> bool {
        if !call_node.get_first_child(ast).unwrap().is_name(ast) {
            if NodeUtil::is_function_object_call(ast, call_node) {
                if !self.assume_strict_this && !fn_node.is_arrow_function(ast) {
                    let this_value = call_node.get_second_child(ast);
                    if this_value.is_none_or(|this_value| !this_value.is_this(ast)) {
                        return false;
                    }
                }
            } else if NodeUtil::is_function_object_apply(ast, call_node) {
                return false;
            }
        }

        true
    }

    // port: FunctionInjector#hasSpreadCallArgument
    fn has_spread_call_argument(ast: &Ast, call_node: NodeId) -> bool {
        check_argument!(
            NodeUtil::is_normal_or_opt_chain_call(ast, call_node),
            "%s",
            call_node.to_string(ast)
        );
        let mut arg = call_node.get_second_child(ast);
        while let Some(current) = arg {
            if current.is_spread(ast) {
                return true;
            }
            arg = current.get_next(ast);
        }
        false
    }

    /// Inline a function into the call site.
    // port: FunctionInjector#inline
    pub fn inline(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_name: &JsString,
        fn_node: NodeId,
    ) -> NodeId {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        self.internal_inline(compiler, r#ref, fn_name, fn_node)
    }

    /// Inline a function into the call site. Note that this unsafe version doesn't verify if
    /// the AST is normalized. You should use `inline` instead, unless you are 100% certain that
    /// the bit of code you're inlining is safe without being normalized first.
    // port: FunctionInjector#unsafeInline
    pub fn unsafe_inline(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_name: &JsString,
        fn_node: NodeId,
    ) -> NodeId {
        self.internal_inline(compiler, r#ref, fn_name, fn_node)
    }

    // port: FunctionInjector#internalInline
    fn internal_inline(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_name: &JsString,
        fn_node: NodeId,
    ) -> NodeId {
        let result = if r#ref.mode == InliningMode::DIRECT {
            self.inline_return_value(compiler, r#ref, fn_node)
        } else {
            self.inline_function(compiler, r#ref, fn_node, fn_name)
        };
        compiler.report_change_to_enclosing_scope(result);
        result
    }

    /// Inline a function that fulfills the requirements of canInlineReferenceDirectly into the
    /// call site, replacing only the CALL node.
    // port: FunctionInjector#inlineReturnValue
    fn inline_return_value(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_node: NodeId,
    ) -> NodeId {
        let call_node = r#ref.call_node;
        let block = fn_node.get_last_child(compiler).unwrap();

        // NOTE: As the normalize pass guarantees globals aren't being
        // shadowed and an expression can't introduce new names, there is
        // no need to check for conflicts.

        // Create an paramName -> argument value map, checking for side effects.
        let param_to_arg_map = self
            .function_argument_injector
            .get_function_call_parameter_map(
                compiler,
                fn_node,
                call_node,
                &*self.safe_name_id_supplier,
            );
        let mut param_replacements: IndexMap<JsString, NodeId> = IndexMap::<_, _>::default();
        for (key, value) in &param_to_arg_map {
            param_replacements.insert(key.clone(), value.arg());
        }

        let new_expression;
        if !block.has_children(compiler) {
            let src_location = block;
            new_expression = NodeUtil::new_undefined_node(compiler, Some(src_location));
        } else {
            let return_node = block.get_first_child(compiler).unwrap();
            check_argument!(
                return_node.is_return(compiler),
                "%s",
                return_node.to_string(compiler)
            );

            // Clone the return node first.
            let safe_return_node = return_node.clone_tree(compiler);
            // Java passes a null compiler here; inject only reads it when it replaces `this` with
            // a non-`this` value, which canInlineReferenceDirectly never allows for this mode.
            let inline_result = self.function_argument_injector.inject(
                compiler,
                safe_return_node,
                None,
                &mut param_replacements,
            );
            check_argument!(safe_return_node == inline_result);
            new_expression = safe_return_node.remove_first_child(compiler).unwrap();
            NodeUtil::mark_new_scopes_changed(compiler, new_expression);
        }

        // If the call site had a cast ensure it's persisted to the new expression that replaces
        // it.
        let type_before_cast = call_node.get_jstype_before_cast(compiler);
        if type_before_cast.is_some() {
            new_expression.set_jstype_before_cast(compiler, type_before_cast);
            let call_type = call_node.get_jstype(compiler);
            new_expression.set_jstype(compiler, call_type);
        }
        // If the new expression has no color or the UNKNOWN color, attach the color the call
        // node. It may be more accurate if the call node was in a cast (we don't track
        // information about casts, though)
        if call_node.has_color(compiler) && call_node.is_color_from_type_cast(compiler) {
            let color = call_node.get_color(compiler);
            new_expression.set_color(compiler, color);
            new_expression.set_color_from_type_cast(compiler);
        }
        call_node.replace_with(compiler, new_expression);
        NodeUtil::mark_functions_deleted(compiler, call_node);
        new_expression
    }

    /// Determine which, if any, of the supported types the call site is.
    ///
    /// Constant vars are treated differently so that we don't break their const-ness when we
    /// decompose the expression. Once the CONSTANT_VAR annotation is used everywhere instead of
    /// coding conventions, we should just teach this pass how to remove the annotation.
    // port: FunctionInjector#classifyCallSite
    fn classify_call_site(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
    ) -> CallSiteType {
        let call_node = r#ref.call_node;
        let parent = call_node.get_parent(compiler).unwrap();
        let grand_parent = parent.get_parent(compiler);

        // Verify the call site:
        if NodeUtil::is_expr_call(compiler, parent) {
            // This is a simple call. Example: "foo();".
            return CallSiteType::SIMPLE_CALL;
        } else if NodeUtil::is_expr_assign(compiler, grand_parent.unwrap())
            && !NodeUtil::is_name_decl_or_simple_assign_lhs(compiler, call_node, parent)
            && parent.get_first_child(compiler).unwrap().is_name(compiler)
            // TODO(nicksantos): Remove this once everyone is using
            // the CONSTANT_VAR annotation. We know how to remove that.
            && !NodeUtil::is_constant_name(compiler, parent.get_first_child(compiler).unwrap())
        {
            // This is a simple assignment.  Example: "x = foo();"
            return CallSiteType::SIMPLE_ASSIGNMENT;
        } else if parent.is_name(compiler)
            // TODO(nicksantos): Remove this once everyone is using the CONSTANT_VAR annotation.
            && !NodeUtil::is_constant_name(compiler, parent)
            // Note: not let or const. See InlineFunctionsTest.testInlineFunctions35
            && grand_parent.unwrap().is_var(compiler)
            && grand_parent.unwrap().has_one_child(compiler)
        {
            // This is a var declaration.  Example: "var x = foo();"
            // TODO(johnlenz): Should we be checking for constants on the
            // left-hand-side of the assignments and handling them as EXPRESSION?
            return CallSiteType::VAR_DECL_SIMPLE_ASSIGNMENT;
        } else {
            let logging = self.decomposer_reads.borrow().is_some();
            if logging {
                self.logged_decomposer_uses.fetch_add(1, Ordering::Relaxed);
            }
            let exposure =
                self.with_decomposer(compiler, r#ref.scope, logging, |decomposer, compiler| {
                    let exposure = decomposer.can_expose_expression(compiler, call_node);
                    if logging && let Some(reads) = self.decomposer_reads.borrow_mut().as_mut() {
                        reads.extend(decomposer.take_side_effected_reads());
                    }
                    exposure
                });
            match exposure {
                DecompositionType::MOVABLE => {
                    return CallSiteType::EXPRESSION;
                }
                DecompositionType::DECOMPOSABLE => {
                    return CallSiteType::DECOMPOSABLE_EXPRESSION;
                }
                DecompositionType::UNDECOMPOSABLE => {}
            }
        }

        CallSiteType::UNSUPPORTED
    }

    /// Rust-only (performance divergence): runs `f` with a reusable `ExpressionDecomposer` whose
    /// scope is updated to `scope`, avoiding per-call-site `known_constant_functions.clone()` and
    /// `AstFactory` allocations while keeping `decomposer_uses` accounting exact.
    // port: FunctionInjector#getDecomposer
    fn with_decomposer<R>(
        &self,
        compiler: &mut AbstractCompiler,
        scope: Scope,
        logging: bool,
        f: impl FnOnce(&mut ExpressionDecomposer, &mut AbstractCompiler) -> R,
    ) -> R {
        self.decomposer_uses.fetch_add(1, Ordering::Relaxed);
        let slot = if logging {
            &self.cached_logging_decomposer
        } else {
            &self.cached_decomposer
        };
        let mut guard = slot.borrow_mut();
        let decomposer = match guard.as_mut() {
            Some(d) => {
                d.set_scope(scope);
                d
            }
            None => {
                let mut d = compiler.create_expression_decomposer(
                    self.safe_name_id_supplier.clone(),
                    self.known_constant_functions.clone(),
                    scope,
                );
                if logging {
                    d.start_logging_side_effected_reads();
                }
                guard.insert(d)
            }
        };
        f(decomposer, compiler)
    }

    /// Rust-only: how often this injector made an expression decomposer. A decomposer reads the
    /// names of all candidate functions and the declarations of names used around the call, which
    /// lie outside the call site and the candidate: `InlineFunctions` does not keep an answer
    /// whose computation made one.
    pub(crate) fn decomposer_uses(&self) -> u64 {
        self.decomposer_uses.load(Ordering::Relaxed)
    }

    /// Rust-only (performance divergence): logs, until `take_decomposer_reads`, what the
    /// decomposers `classify_call_site` makes read beyond the call's statement: the answers of
    /// `ExpressionDecomposer::is_side_effected_tree_unsafe`, which an `InlineFunctions` answer
    /// kept under them asks again (`InlineFunctions` keeps no answer whose computation made a
    /// decomposer without the log: `logged_decomposer_uses`).
    pub(crate) fn start_logging_decomposer_reads(&self) {
        *self.decomposer_reads.borrow_mut() = Some(Vec::new());
    }

    /// Rust-only: the reads logged since `start_logging_decomposer_reads`; the log is off again.
    pub(crate) fn take_decomposer_reads(&self) -> Vec<(NodeId, bool)> {
        self.decomposer_reads
            .borrow_mut()
            .take()
            .unwrap_or_default()
    }

    /// Rust-only: how many of the `decomposer_uses` were made with the log on.
    pub(crate) fn logged_decomposer_uses(&self) -> u64 {
        self.logged_decomposer_uses.load(Ordering::Relaxed)
    }

    /// Rust-only: a decomposer with this injector's known constant functions that answers in
    /// `scope`, for asking logged reads again (not counted in `decomposer_uses`).
    pub(crate) fn decomposer_for_reads(
        &self,
        compiler: &mut AbstractCompiler,
        scope: Scope,
    ) -> ExpressionDecomposer {
        compiler.create_expression_decomposer(
            self.safe_name_id_supplier.clone(),
            self.known_constant_functions.clone(),
            scope,
        )
    }

    /// Rust-only: whether decomposition is allowed by this injector.
    #[inline]
    pub(crate) fn allow_decomposition(&self) -> bool {
        self.allow_decomposition
    }

    /// If required, rewrite the statement containing the call expression.
    // port: FunctionInjector#maybePrepareCall
    pub fn maybe_prepare_call(&self, compiler: &mut AbstractCompiler, r#ref: &Reference) {
        let call_site_type = self.classify_call_site(compiler, r#ref);
        call_site_type.prepare(self, compiler, r#ref);
    }

    /// Inline a function which fulfills the requirements of canInlineReferenceAsStatementBlock
    /// into the call site, replacing the parent expression.
    // port: FunctionInjector#inlineFunction
    fn inline_function(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_node: NodeId,
        fn_name: &JsString,
    ) -> NodeId {
        let call_node = r#ref.call_node;
        let parent = call_node.get_parent(compiler).unwrap();
        let grand_parent = parent.get_parent(compiler).unwrap();

        // TODO(johnlenz): Consider storing the callSite classification in the
        // reference object and passing it in here.
        let call_site_type = self.classify_call_site(compiler, r#ref);
        check_argument!(call_site_type != CallSiteType::UNSUPPORTED);

        // Store the name for the result. This will be used to
        // replace "return expr" statements with "resultName = expr"
        // to replace
        let result_name: Option<JsString>;
        let mut needs_default_return_result = true;
        match call_site_type {
            CallSiteType::SIMPLE_ASSIGNMENT => {
                let name = parent
                    .get_first_child(compiler)
                    .unwrap()
                    .get_string(compiler);
                Self::remove_constant_var_annotation(compiler, r#ref.scope, &name);
                result_name = Some(name);
            }
            CallSiteType::VAR_DECL_SIMPLE_ASSIGNMENT => {
                let name = parent.get_string(compiler);
                Self::remove_constant_var_annotation(compiler, r#ref.scope, &name);
                result_name = Some(name);
            }
            CallSiteType::SIMPLE_CALL => {
                result_name = None; // "foo()" doesn't need a result.
                needs_default_return_result = false;
            }
            CallSiteType::EXPRESSION => {
                panic!("Movable expressions must be moved before inlining.")
            }
            CallSiteType::DECOMPOSABLE_EXPRESSION => {
                panic!("Decomposable expressions must be decomposed before inlining.")
            }
            _ => panic!("Unexpected call site type."),
        }

        let is_call_in_loop = NodeUtil::is_within_loop(compiler, call_node);
        let new_block = match *FAST_BLOCK_INLINE_MODE {
            FastBlockInlineMode::On => self
                .try_fast_mutate_block(
                    compiler,
                    fn_name,
                    fn_node,
                    call_node,
                    result_name.as_ref(),
                    needs_default_return_result,
                    is_call_in_loop,
                )
                .unwrap_or_else(|| {
                    let mutator =
                        FunctionToBlockMutator::new(compiler, self.safe_name_id_supplier.clone());
                    mutator.mutate(
                        compiler,
                        fn_name,
                        fn_node,
                        call_node,
                        result_name.as_ref(),
                        needs_default_return_result,
                        is_call_in_loop,
                    )
                }),
            FastBlockInlineMode::Off => {
                let mutator =
                    FunctionToBlockMutator::new(compiler, self.safe_name_id_supplier.clone());
                mutator.mutate(
                    compiler,
                    fn_name,
                    fn_node,
                    call_node,
                    result_name.as_ref(),
                    needs_default_return_result,
                    is_call_in_loop,
                )
            }
            FastBlockInlineMode::Verify => self.verify_fast_mutate_block(
                compiler,
                fn_name,
                fn_node,
                call_node,
                result_name.as_ref(),
                needs_default_return_result,
                is_call_in_loop,
            ),
        };
        NodeUtil::mark_new_scopes_changed(compiler, new_block);

        // TODO(nicksantos): Create a common mutation function that
        // can replace either a VAR name assignment, assignment expression or
        // a EXPR_RESULT.
        match call_site_type {
            CallSiteType::VAR_DECL_SIMPLE_ASSIGNMENT => {
                // Remove the call from the name node.
                let first_child = parent.remove_first_child(compiler).unwrap();
                NodeUtil::mark_functions_deleted(compiler, first_child);
                check_state!(!parent.has_children(compiler));
                // Add the call, after the VAR.
                new_block.insert_after(compiler, grand_parent);
            }
            CallSiteType::SIMPLE_ASSIGNMENT => {
                // The assignment is now part of the inline function so
                // replace it completely.
                check_state!(grand_parent.is_expr_result(compiler));
                grand_parent.replace_with(compiler, new_block);
                NodeUtil::mark_functions_deleted(compiler, grand_parent);
            }
            CallSiteType::SIMPLE_CALL => {
                // If nothing is looking at the result just replace the call.
                check_state!(parent.is_expr_result(compiler));
                parent.replace_with(compiler, new_block);
                NodeUtil::mark_functions_deleted(compiler, parent);
            }
            _ => panic!("Unexpected call site type."),
        }

        new_block
    }

    // port: FunctionInjector#removeConstantVarAnnotation
    fn remove_constant_var_annotation(
        compiler: &mut AbstractCompiler,
        scope: Scope,
        name: &JsString,
    ) {
        let var = scope.get_var(compiler, name);
        let name_node = match var {
            None => None,
            Some(var) => var.get_name_node(compiler),
        };
        let Some(name_node) = name_node else {
            return;
        };

        if name_node.is_declared_constant_var(compiler) {
            name_node.set_declared_constant_var(compiler, false);
        }
    }

    /// Checks if the given function matches the criteria for an inlinable function, and if so,
    /// adds it to our set of inlinable functions.
    // port: FunctionInjector#isDirectCallNodeReplacementPossible
    pub fn is_direct_call_node_replacement_possible(ast: &Ast, fn_node: NodeId) -> bool {
        // Only inline single-statement functions
        let block = NodeUtil::get_function_body(ast, fn_node);

        // Check if this function is suitable for direct replacement of a CALL node:
        // a function that consists of single return that returns an expression.
        if !block.has_children(ast) {
            // special case empty functions.
            return true;
        } else if block.has_one_child(ast) {
            // Only inline functions that return something.
            if block.get_first_child(ast).unwrap().is_return(ast)
                && block.get_first_first_child(ast).is_some()
            {
                return true;
            }
        }

        false
    }

    /// Rust-only (performance divergence): fast read-only rejection of call sites that fail
    /// `can_inline_reference_to_function`'s pre-mode checks without needing a materialized `Scope`.
    pub(crate) fn quick_reject_call_without_scope(
        &self,
        ast: &Ast,
        call_node: NodeId,
        fn_node: NodeId,
        is_global_scope: bool,
        references_this: bool,
        contains_closures: bool,
    ) -> bool {
        if !self.is_supported_call_type(ast, call_node, fn_node)
            || Self::has_spread_call_argument(ast, call_node)
        {
            return true;
        }
        if contains_closures && (!is_global_scope || NodeUtil::is_within_loop(ast, call_node)) {
            return true;
        }
        references_this && !NodeUtil::is_function_object_call(ast, call_node)
    }

    /// Rust-only (performance divergence): evaluates `DIRECT` inlining eligibility without
    /// materializing a `Scope` (which `can_inline_reference_directly` never reads).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn can_inline_reference_directly_without_scope(
        &self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        fn_node: NodeId,
        names_to_alias: &IndexSet<JsString>,
        is_global_scope: bool,
        references_this: bool,
        contains_closures: bool,
    ) -> CanInlineResult {
        if self.quick_reject_call_without_scope(
            compiler,
            call_node,
            fn_node,
            is_global_scope,
            references_this,
            contains_closures,
        ) {
            return CanInlineResult::NO;
        }
        self.can_inline_reference_directly_node(compiler, call_node, fn_node, names_to_alias)
    }

    /// Rust-only (performance divergence): runs only `classify_call_site` + `allow_decomposition`
    /// for a `BLOCK` call site whose pre-mode checks and `call_meets_block_inlining_requirements`
    /// already passed during parallel pre-screening.
    pub(crate) fn can_inline_block_with_prechecked_reqs(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
    ) -> CanInlineResult {
        let call_site_type = self.classify_call_site(compiler, r#ref);
        if call_site_type == CallSiteType::UNSUPPORTED {
            return CanInlineResult::NO;
        }
        if call_site_type == CallSiteType::DECOMPOSABLE_EXPRESSION
            || call_site_type == CallSiteType::EXPRESSION
        {
            if !self.allow_decomposition {
                CanInlineResult::NO
            } else {
                CanInlineResult::AFTER_PREPARATION
            }
        } else {
            CanInlineResult::YES
        }
    }

    /// Rust-only (performance divergence): seeds `inner_function_cache` and `references_eval_cache`
    /// from persistent `InlineFunctions` caller facts so serial fallback does not re-walk unchanged
    /// caller functions.
    pub(crate) fn seed_caller_facts(
        &mut self,
        caller_fn: NodeId,
        inner_fn: Option<Option<NodeId>>,
        references_eval: Option<bool>,
    ) {
        let mapped = match inner_fn {
            Some(None) => InnerFunction::NoFunctions,
            Some(Some(n)) => InnerFunction::One(n),
            None => InnerFunction::MultipleFunctions,
        };
        self.inner_function_cache.entry(caller_fn).or_insert(mapped);
        if let Some(eval) = references_eval {
            self.references_eval_cache.entry(caller_fn).or_insert(eval);
        }
    }

    /// Determines whether a function can be inlined at a particular call site. There are several
    /// criteria that the function and reference must hold in order for the functions to be
    /// inlined: - It must be a simple call, or assignment, or var initialization.
    ///
    /// ```text
    ///    f();
    ///    a = foo();
    ///    var a = foo();
    /// ```
    // port: FunctionInjector#canInlineReferenceAsStatementBlock
    fn can_inline_reference_as_statement_block(
        &mut self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_node: NodeId,
        names_to_alias: &IndexSet<JsString>,
    ) -> CanInlineResult {
        let call_site_type = self.classify_call_site(compiler, r#ref);
        if call_site_type == CallSiteType::UNSUPPORTED {
            return CanInlineResult::NO;
        }

        if !self.allow_decomposition
            && (call_site_type == CallSiteType::DECOMPOSABLE_EXPRESSION
                || call_site_type == CallSiteType::EXPRESSION)
        {
            return CanInlineResult::NO;
        }

        if !self.call_meets_block_inlining_requirements(compiler, r#ref, fn_node, names_to_alias) {
            return CanInlineResult::NO;
        }

        if call_site_type == CallSiteType::DECOMPOSABLE_EXPRESSION
            || call_site_type == CallSiteType::EXPRESSION
        {
            CanInlineResult::AFTER_PREPARATION
        } else {
            CanInlineResult::YES
        }
    }

    /// Returns whether or not `fn` includes a call to `eval` in its scope.
    ///
    /// Results are cached to make subsequent calls faster.
    // port: FunctionInjector#referencesEval
    fn references_eval(&mut self, ast: &Ast, r#fn: NodeId) -> bool {
        check_state!(r#fn.is_function(ast));

        let cached = self.references_eval_cache.get(&r#fn).copied();
        if let Some(cached) = cached {
            return cached;
        }

        let result = references_eval_fast(ast, r#fn);
        self.references_eval_cache.insert(r#fn, result);
        result
    }

    /// Returns any inner function or non-static class field initializer of `container_fn`.
    ///
    /// Non-static class field initializers are treated like inner functions because they are
    /// evaluated later, once per instantiation, and may capture locals.
    ///
    /// If there are no inner functions, or multilple inner functions, the sentinel values
    /// NO_FUNCTIONS, MULTIPLE_FUNCTIONS are returned respectively.
    // port: FunctionInjector#innerFunctionOf
    fn inner_function_of(&mut self, ast: &mut Ast, container_fn: NodeId) -> InnerFunction {
        check_state!(container_fn.is_function(ast));

        let cached = self.inner_function_cache.get(&container_fn).copied();
        if let Some(cached) = cached {
            return cached;
        }

        // Rust-only (performance divergence): short-circuit as soon as a 2nd inner function or
        // non-static class field initializer is seen instead of walking the entire subtree and
        // collecting every inner function into a Vec.
        fn walk(ast: &Ast, n: NodeId, container_fn: NodeId, found: &mut InnerFunction) {
            if n != container_fn
                && NodeUtil::is_function_or_non_static_class_field_initializer(ast, n)
            {
                match *found {
                    InnerFunction::NoFunctions => *found = InnerFunction::One(n),
                    InnerFunction::One(_) => {
                        *found = InnerFunction::MultipleFunctions;
                        return;
                    }
                    InnerFunction::MultipleFunctions => return,
                }
            }
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                walk(ast, child, container_fn, found);
                if *found == InnerFunction::MultipleFunctions {
                    return;
                }
                c = child.get_next(ast);
            }
        }
        let mut cached = InnerFunction::NoFunctions;
        walk(ast, container_fn, container_fn, &mut cached);

        self.inner_function_cache.insert(container_fn, cached);
        cached
    }

    /// Determines whether a function can be inlined at a particular call site. - Don't inline if
    /// the calling function contains an inner function and inlining would introduce new globals.
    // port: FunctionInjector#callMeetsBlockInliningRequirements
    fn call_meets_block_inlining_requirements(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_ref: &Reference,
        callee_fn: NodeId,
        names_to_alias: &IndexSet<JsString>,
    ) -> bool {
        // Note: functions that contain function definitions are filtered out
        // in isCandidateFunction.

        // TODO(johnlenz): Determining if the called function contains VARs
        // or if the caller contains inner functions accounts for 20% of the
        // run-time cost of this pass.
        //
        // Note that as of 2019-10-11, "eval" and function checking are cached so this may be
        // less of an issue.

        // Don't inline functions with var declarations into a scope with inner
        // functions as the new vars would leak into the inner function and
        // cause memory leaks.
        let callee_contains_vars = NodeUtil::has(
            compiler,
            NodeUtil::get_function_body(compiler, callee_fn),
            &|ast, n| MatchDeclaration.apply(ast, n),
            &|ast, n| MatchShallowStatement.apply(ast, n),
        );

        let mut forbid_temps = false;
        let hoist_scope = call_ref.scope.get_closest_hoist_scope(compiler).unwrap();
        if !hoist_scope.is_global(compiler) {
            let caller_fn = hoist_scope
                .get_root_node(compiler)
                .get_parent(compiler)
                .unwrap();

            // Don't allow any new vars into a scope that contains eval or one
            // that contains functions (excluding the function being inlined).
            // Rust-only (performance divergence): check `inner_function_of` (short-circuiting on
            // the 2nd inner function) BEFORE `references_eval` (which must scan the entire caller
            // body when no `eval` is present). Both are pure predicates so order is irrelevant.
            let inner_fn = self.inner_function_of(compiler, caller_fn);
            let callee_is_only_inner_fn =
                inner_fn == InnerFunction::NoFunctions || inner_fn == InnerFunction::One(callee_fn);
            if !callee_is_only_inner_fn {
                forbid_temps = true;
            } else {
                forbid_temps = self.references_eval(compiler, caller_fn);
            }
        }

        if callee_contains_vars && forbid_temps {
            return false;
        }

        // If the caller contains functions or evals, verify we aren't adding any
        // additional VAR declarations because aliasing is needed.
        if forbid_temps {
            let args = self
                .function_argument_injector
                .get_function_call_parameter_map(
                    compiler,
                    callee_fn,
                    call_ref.call_node,
                    &*self.safe_name_id_supplier,
                );
            let has_args = !args.is_empty();
            if has_args {
                // Limit the inlining
                if !names_to_alias.is_empty() {
                    return false;
                }

                let all_temps = self
                    .function_argument_injector
                    .gather_call_arguments_needing_temps(
                        compiler,
                        callee_fn,
                        &args,
                        names_to_alias,
                        None,
                    );
                if !all_temps.is_empty() {
                    return false;
                }
            }
        }

        true
    }

    /// Determines whether a function can be inlined at a particular call site. There are several
    /// criteria that the function and reference must hold in order for the functions to be
    /// inlined: 1) If a call's arguments have side effects, the corresponding argument in the
    /// function must only be referenced once. For instance, this will not be inlined:
    ///
    /// ```text
    ///     function foo(a) { return a + a }
    ///     x = foo(i++);
    /// ```
    // port: FunctionInjector#canInlineReferenceDirectly
    fn can_inline_reference_directly(
        &self,
        compiler: &mut AbstractCompiler,
        r#ref: &Reference,
        fn_node: NodeId,
        names_to_alias: &IndexSet<JsString>,
    ) -> CanInlineResult {
        self.can_inline_reference_directly_node(compiler, r#ref.call_node, fn_node, names_to_alias)
    }

    fn can_inline_reference_directly_node(
        &self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        fn_node: NodeId,
        names_to_alias: &IndexSet<JsString>,
    ) -> CanInlineResult {
        if !Self::is_direct_call_node_replacement_possible(compiler, fn_node) {
            return CanInlineResult::NO;
        }

        // CALL NODE: [ NAME, ARG1, ARG2, ... ]
        let mut c_arg = call_node.get_second_child(compiler);

        // Functions called via 'call' and 'apply' have a this-object as
        // the first parameter, but this is not part of the called function's
        // parameter list.
        if !call_node
            .get_first_child(compiler)
            .unwrap()
            .is_name(compiler)
        {
            if NodeUtil::is_function_object_call(compiler, call_node) {
                // TODO(johnlenz): Support replace this with a value.
                if !fn_node.is_arrow_function(compiler)
                    && c_arg.is_none_or(|c_arg| !c_arg.is_this(compiler))
                {
                    return CanInlineResult::NO;
                }
                if let Some(arg) = c_arg {
                    c_arg = arg.get_next(compiler);
                }
            } else {
                // ".apply" call should be filtered before this.
                check_state!(!NodeUtil::is_function_object_apply(compiler, call_node));
            }
        }
        let _ = c_arg;

        let args = self
            .function_argument_injector
            .get_function_call_parameter_map(
                compiler,
                fn_node,
                call_node,
                &*self.throwaway_name_supplier,
            );
        let has_args = !args.is_empty();
        if has_args {
            // Limit the inlining
            if !names_to_alias.is_empty() {
                return CanInlineResult::NO;
            }

            let all_temps = self
                .function_argument_injector
                .gather_call_arguments_needing_temps(
                    compiler,
                    fn_node,
                    &args,
                    names_to_alias,
                    None,
                );
            if !all_temps.is_empty() {
                return CanInlineResult::NO;
            }
        }

        CanInlineResult::YES
    }

    /// Determine if inlining the function is likely to reduce the code size.
    // port: FunctionInjector#inliningLowersCost
    #[allow(clippy::too_many_arguments)]
    pub fn inlining_lowers_cost(
        &self,
        compiler: &AbstractCompiler,
        fn_chunk: Option<&JSChunk>,
        fn_node: NodeId,
        refs: &[&Reference],
        names_to_alias: &IndexSet<JsString>,
        is_removable: bool,
        references_this: bool,
    ) -> bool {
        match Self::cost_query(
            compiler,
            fn_chunk,
            fn_node,
            refs,
            names_to_alias,
            is_removable,
            references_this,
        ) {
            Ok(answer) => answer,
            Err(query) => query.lowers_cost(compiler),
        }
    }

    /// Rust-only (performance divergence): the part of `inliningLowersCost` that reads the
    /// references and the chunk graph: its answer where that decides, else the `CostQuery` the
    /// rest of the method answers from the function's subtree alone (on a worker thread too,
    /// see `InlineFunctions::prefill_costs`).
    // port: FunctionInjector#inliningLowersCost
    pub(crate) fn cost_query(
        compiler: &AbstractCompiler,
        fn_chunk: Option<&JSChunk>,
        fn_node: NodeId,
        refs: &[&Reference],
        names_to_alias: &IndexSet<JsString>,
        mut is_removable: bool,
        references_this: bool,
    ) -> Result<bool, CostQuery> {
        let reference_count = refs.len() as i32;
        if reference_count == 0 {
            return Ok(true);
        }

        let mut references_using_block_inlining = 0;

        let mut check_chunks = is_removable && fn_chunk.is_some();
        let chunk_graph = compiler.get_chunk_graph();

        for r#ref in refs {
            if r#ref.mode == InliningMode::BLOCK {
                references_using_block_inlining += 1;
            }

            // Check if any of the references cross the chunk boundaries.
            if check_chunks
                && let Some(ref_chunk) = &r#ref.chunk
                && Some(ref_chunk) != fn_chunk
                && !chunk_graph
                    .unwrap()
                    .depends_on(ref_chunk, fn_chunk.unwrap())
            {
                // Calculate the cost as if the function were non-removable,
                // if it still lowers the cost inline it.
                is_removable = false;
                check_chunks = false; // no need to check additional chunks.
            }
        }

        let references_using_direct_inlining = reference_count - references_using_block_inlining;

        // Don't bother calculating the cost of function for simple functions where
        // possible.
        // However, when inlining a complex function, even a single reference may be
        // larger than the original function if there are many returns (resulting
        // in additional assignments) or many parameters that need to be aliased
        // so use the cost estimating.
        if reference_count == 1 && is_removable && references_using_direct_inlining == 1 {
            return Ok(true);
        }

        Err(CostQuery {
            fn_node,
            reference_count,
            references_using_direct_inlining,
            references_using_block_inlining,
            alias_count: names_to_alias.len() as i32,
            is_removable,
            references_this,
        })
    }
    /// Returns whether inlining will lower cost.
    // port: FunctionInjector#doesLowerCost
    #[allow(clippy::too_many_arguments)]
    fn does_lower_cost(
        ast: &Ast,
        fn_node: NodeId,
        call_cost: i32,
        direct_inlines: i32,
        cost_delta_direct: i32,
        block_inlines: i32,
        cost_delta_block: i32,
        removable: bool,
    ) -> bool {
        // Determine the threshold value for this inequality:
        //     inline_cost < call_cost
        // But solve it for the function declaration size so the size of it
        // is only calculated once and terminated early if possible.

        let fn_instance_count = direct_inlines + block_inlines - if removable { 1 } else { 0 };
        // Prevent division by zero.
        if fn_instance_count == 0 {
            // Special case single reference function that are being block inlined:
            // If the cost of the inline is greater than the function definition size,
            // don't inline.
            return block_inlines <= 0 || cost_delta_block <= 0;
        }

        let cost_delta =
            (direct_inlines * -cost_delta_direct) + (block_inlines * -cost_delta_block);
        let threshold = (call_cost + cost_delta) / fn_instance_count;

        InlineCostEstimator::get_cost_with_threshold(ast, fn_node, threshold + 1) <= threshold
    }

    /// Gets an estimate of the cost in characters of making the function call: the sum of the
    /// identifiers and the separators.
    // port: FunctionInjector#estimateCallCost
    fn estimate_call_cost(ast: &Ast, fn_node: NodeId, references_this: bool) -> i32 {
        let args_node = NodeUtil::get_function_parameters(ast, fn_node);
        let num_args = args_node.get_child_count(ast);

        let mut call_cost = NAME_COST_ESTIMATE + PAREN_COST;
        if num_args > 0 {
            call_cost += (num_args * NAME_COST_ESTIMATE) + ((num_args - 1) * COMMA_COST);
        }

        if references_this {
            // TODO(johnlenz): Update this if we start supporting inlining
            // other functions that reference this.
            // The only functions that reference this that are currently inlined
            // are those that are called via ".call" with an explicit "this".
            call_cost += 5 + 5; // ".call" + "this,"
        }

        call_cost
    }

    /// Returns the difference between the function definition cost and inline cost.
    ///
    /// Rust-only: takes the number of names to alias, the only thing Java reads of the set.
    // port: FunctionInjector#inlineCostDelta
    fn inline_cost_delta_for_aliases(
        ast: &Ast,
        fn_node: NodeId,
        alias_count: i32,
        mode: InliningMode,
    ) -> i32 {
        // The part of the function that is never inlined:
        //    "function xx(xx,xx){}" (15 + (param count * 3) -1;
        let param_count = NodeUtil::get_function_parameters(ast, fn_node).get_child_count(ast);
        let comma_count = if param_count > 1 { param_count - 1 } else { 0 };
        let cost_delta_function_overhead =
            15 + comma_count + (param_count * inline_cost_estimator::ESTIMATED_IDENTIFIER_COST);

        let block = fn_node.get_last_child(ast).unwrap();
        if !block.has_children(ast) {
            // Assume the inline cost is zero for empty functions.
            return -cost_delta_function_overhead;
        }

        if mode == InliningMode::DIRECT {
            // The part of the function that is inlined using direct inlining:
            //    "return " (7)
            -(cost_delta_function_overhead + 7)
        } else {
            // Originally, we estimated purely base on the function code size, relying
            // on later optimizations. But that did not produce good results, so here
            // we try to estimate the something closer to the actual inlined coded.

            // NOTE 1: Result overhead is only if there is an assignment, but
            // getting that information would require some refactoring.
            // NOTE 2: The aliasing overhead is currently an under-estimate,
            // as some parameters are aliased because of the parameters used.
            // Perhaps we should just assume all parameters will be aliased?
            let inline_block_overhead = 4; // "X:{}"
            let per_return_overhead = 2; // "return" --> "break X"
            let per_return_result_overhead = 3; // "XX="
            let per_alias_overhead = 3; // "XX="

            // TODO(johnlenz): Counting the number of returns is relatively expensive.
            //   This information should be determined during the traversal and cached.
            let return_count =
                NodeUtil::get_node_type_reference_count(ast, block, Token::RETURN, &|ast, n| {
                    MatchShallowStatement.apply(ast, n)
                });
            let result_count = if return_count > 0 {
                return_count - 1
            } else {
                0
            };
            let base_overhead = if return_count > 0 {
                inline_block_overhead
            } else {
                0
            };

            let overhead = base_overhead
                + return_count * per_return_overhead
                + result_count * per_return_result_overhead
                + alias_count * per_alias_overhead;

            overhead - cost_delta_function_overhead
        }
    }

    /// Store the names of known constants to be used when classifying call-sites in
    /// expressions.
    // port: FunctionInjector#setKnownConstantFunctions
    pub fn set_known_constant_functions(&mut self, known_constant_functions: IndexSet<JsString>) {
        // This is only expected to be set once. The same set should be used
        // when evaluating call-sites and inlining calls.
        check_state!(self.known_constant_functions.is_empty());
        self.known_constant_functions = known_constant_functions;
        *self.cached_decomposer.borrow_mut() = None;
        *self.cached_logging_decomposer.borrow_mut() = None;
    }

    /// Rust-only (performance divergence): fast direct equivalent of
    /// `FunctionToBlockMutator::mutate` for simple functions (plain `NAME` parameters, no
    /// `LABEL`/`FUNCTION`/`CLASS`/`CATCH`/`IMPORT`/`EXPORT`, no nested-block `LET`/`CONST`, no
    /// destructuring declarations, and no local name colliding with a parameter). Skips creating
    /// orphan `SCRIPT`/`ROOT` wrappers, `SyntacticScopeCreator` + `ScopeContext::of`
    /// (`record_changes`), `MakeDeclaredNamesUnique`, `RenameLabels`, and
    /// `rewrite_function_declarations` while consuming the exact same unique-ID suppliers in the
    /// exact same order and producing bit-for-bit identical AST, props, and JSDoc.
    #[allow(clippy::too_many_arguments)]
    fn try_fast_mutate_block(
        &self,
        compiler: &mut AbstractCompiler,
        fn_name: &JsString,
        fn_node: NodeId,
        call_node: NodeId,
        result_name: Option<&JsString>,
        needs_default_result: bool,
        is_call_in_loop: bool,
    ) -> Option<NodeId> {
        let local_id_supplier = compiler.get_unique_name_id_supplier();
        self.try_fast_mutate_block_with_suppliers(
            compiler,
            &*local_id_supplier,
            &*self.safe_name_id_supplier,
            fn_name,
            fn_node,
            call_node,
            result_name,
            needs_default_result,
            is_call_in_loop,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_fast_mutate_block(
        &self,
        compiler: &mut AbstractCompiler,
        fn_name: &JsString,
        fn_node: NodeId,
        call_node: NodeId,
        result_name: Option<&JsString>,
        needs_default_result: bool,
        is_call_in_loop: bool,
    ) -> NodeId {
        let mutator = FunctionToBlockMutator::new(compiler, self.safe_name_id_supplier.clone());
        let ref_block = mutator.mutate(
            compiler,
            fn_name,
            fn_node,
            call_node,
            result_name,
            needs_default_result,
            is_call_in_loop,
        );
        // Run the fast mutator with deterministic test suppliers so it does not shift compiler
        // IDs, then verify AST structure, tokens, props, JSDoc, and normalized renamed identifiers.
        let mock_local_id = AtomicI32::new(0);
        let mock_safe_id = AtomicI32::new(0);
        let mock_local = || mock_local_id.fetch_add(1, Ordering::Relaxed).to_string();
        let mock_safe = || mock_safe_id.fetch_add(1, Ordering::Relaxed).to_string();
        if let Some(fast_block) = self.try_fast_mutate_block_with_suppliers(
            compiler,
            &mock_local,
            &mock_safe,
            fn_name,
            fn_node,
            call_node,
            result_name,
            needs_default_result,
            is_call_in_loop,
        ) {
            assert_blocks_match_modulo_inline_ids(compiler, ref_block, fast_block);
        }
        ref_block
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fast_mutate_block_with_suppliers(
        &self,
        compiler: &mut AbstractCompiler,
        local_id_supplier: &(dyn Fn() -> String + Send + Sync),
        safe_name_id_supplier: &(dyn Fn() -> String + Send + Sync),
        fn_name: &JsString,
        fn_node: NodeId,
        call_node: NodeId,
        result_name: Option<&JsString>,
        needs_default_result: bool,
        is_call_in_loop: bool,
    ) -> Option<NodeId> {
        let simple = analyze_simple_block_fn(&compiler.ast, fn_node)?;

        let new_fn_node = fn_node.clone_tree(compiler);
        let new_params = NodeUtil::get_function_parameters(compiler, new_fn_node);
        let new_block = NodeUtil::get_function_body(compiler, new_fn_node);

        // Step 1: Make local names (params, then body vars/top-level lets/consts) unique in exact
        // `MakeDeclaredNamesUnique` + `InlineRenamer` order.
        let total_locals = simple.param_names.len() + simple.body_local_names.len();
        if total_locals > 0 {
            let default_conv = ClosureCodingConvention::new();
            let convention: &dyn CodingConvention = compiler
                .get_options()
                .get_coding_convention_ref()
                .unwrap_or(&default_conv);
            let mut pairs: Vec<(JsString, JsString)> = Vec::with_capacity(total_locals);
            let mut mask = 0u64;
            for name in simple
                .param_names
                .iter()
                .chain(simple.body_local_names.iter())
            {
                let renamed = inline_rename_unique(convention, local_id_supplier, name);
                mask |= 1u64 << (name.hash_bits_u32() & 63);
                pairs.push((name.clone(), renamed));
            }
            if pairs.len() <= 16 {
                rename_inline_names_slice(compiler, new_params, &pairs, mask, is_call_in_loop);
                rename_inline_names_slice(compiler, new_block, &pairs, mask, is_call_in_loop);
            } else {
                let mut map: LookupMap<JsString, JsString> = LookupMap::with_capacity(pairs.len());
                for (k, v) in pairs {
                    map.insert(k, v);
                }
                rename_inline_names_map(compiler, new_params, &map, mask, is_call_in_loop);
                rename_inline_names_map(compiler, new_block, &map, mask, is_call_in_loop);
            }
        }

        // Step 2: Argument aliasing and injection.
        let can_skip_args = simple.param_names.is_empty()
            && !simple.has_this
            && call_node.get_second_child(compiler).is_none()
            && !NodeUtil::is_function_object_apply(compiler, call_node);

        if can_skip_args {
            new_block.detach(compiler);
        } else {
            let modified_parameters = if simple.param_names.is_empty() {
                IndexSet::<JsString>::default()
            } else {
                self.function_argument_injector
                    .find_modified_parameters(compiler, new_fn_node)
            };
            let args = self
                .function_argument_injector
                .get_function_call_parameter_map(
                    compiler,
                    new_fn_node,
                    call_node,
                    safe_name_id_supplier,
                );
            let has_args = !args.is_empty();
            let all_names_to_alias = if has_args {
                self.function_argument_injector
                    .gather_call_arguments_needing_temps(
                        compiler,
                        new_fn_node,
                        &args,
                        &modified_parameters,
                        None,
                    )
            } else {
                IndexSet::<JsString>::default()
            };

            new_block.detach(compiler);

            if has_args {
                let inline_result = self.fast_alias_and_inline_arguments(
                    compiler,
                    new_block,
                    &args,
                    &all_names_to_alias,
                    safe_name_id_supplier,
                );
                check_state!(new_block == inline_result);
            }
        }

        // Step 3: Initialize uninitialized vars if called in a loop.
        if is_call_in_loop && simple.has_var_or_let {
            fast_fix_uninitialized_var_declarations(compiler, new_block, new_block, false);
        }

        // Step 4: Always consume 1 ID for label name (exact parity with FunctionToBlockMutator),
        // then replace returns.
        let label_name = fast_get_label_name_for_function(fn_name, safe_name_id_supplier);
        let root = fast_replace_returns(
            compiler,
            new_block,
            simple.return_count,
            result_name,
            &label_name,
            needs_default_result,
        );
        Some(root)
    }

    // Mirror of FunctionToBlockMutator#aliasAndInlineArguments
    fn fast_alias_and_inline_arguments(
        &self,
        compiler: &mut AbstractCompiler,
        fn_template_root: NodeId,
        param_to_arg_map: &IndexMap<JsString, ParamArgPair>,
        names_to_alias: &IndexSet<JsString>,
        safe_name_id_supplier: &(dyn Fn() -> String + Send + Sync),
    ) -> NodeId {
        if names_to_alias.is_empty() {
            let mut replacements: IndexMap<JsString, NodeId> =
                IndexMap::with_capacity_and_hasher(param_to_arg_map.len(), Default::default());
            for (key, value) in param_to_arg_map {
                replacements.insert(key.clone(), value.arg());
            }
            let result = self.function_argument_injector.inject(
                compiler,
                fn_template_root,
                None,
                &mut replacements,
            );
            check_state!(result == fn_template_root);
            return result;
        }

        let this_key = &*THIS_MARKER_JS;
        let mut param_replacements: IndexMap<JsString, NodeId> =
            IndexMap::with_capacity_and_hasher(param_to_arg_map.len(), Default::default());
        let mut new_aliases_to_add: Vec<NodeId> = Vec::with_capacity(names_to_alias.len());
        for (name, arg) in param_to_arg_map {
            if !names_to_alias.contains(name) {
                param_replacements.insert(name.clone(), arg.arg());
                continue;
            }
            if name == this_key {
                let references_this =
                    NodeUtil::references_enclosing_receiver(compiler, fn_template_root);
                let original_value = arg.arg();
                let mut replacement = original_value;
                if !original_value.is_this(compiler)
                    && (references_this
                        || compiler
                            .get_ast_analyzer()
                            .may_have_side_effects(compiler, original_value))
                {
                    let new_name = format!("JSCompiler_inline_this_{}", safe_name_id_supplier());
                    let new_value = original_value.clone_tree(compiler);
                    let new_node =
                        NodeUtil::new_var_node(compiler, new_name.as_str(), Some(new_value))
                            .srcref_tree_if_missing(compiler, new_value);
                    new_aliases_to_add.push(new_node);
                    replacement =
                        IR::name(compiler, new_name.as_str()).srcref_tree(compiler, new_value);
                }
                param_replacements.insert(this_key.clone(), replacement);
            } else {
                let new_name = arg.param_node().clone_node(compiler);
                let new_value = arg.arg().clone_tree(compiler);
                new_name.srcref(compiler, new_value);
                let new_node = IR::var_with_value(compiler, new_name, new_value)
                    .srcref_tree_if_missing(compiler, new_value);
                new_aliases_to_add.push(new_node);
            }
        }

        let result = self.function_argument_injector.inject(
            compiler,
            fn_template_root,
            None,
            &mut param_replacements,
        );
        check_state!(result == fn_template_root);

        for n in new_aliases_to_add.into_iter().rev() {
            fn_template_root.add_child_to_front(compiler, n);
        }
        result
    }
}

struct SimpleBlockFnAnalysis {
    param_names: Vec<JsString>,
    body_local_names: Vec<JsString>,
    has_this: bool,
    has_var_or_let: bool,
    return_count: usize,
}

fn analyze_simple_block_fn(ast: &Ast, fn_node: NodeId) -> Option<SimpleBlockFnAnalysis> {
    let args_js = arguments_interned_js();
    let this_js = &*THIS_MARKER_JS;
    let params = NodeUtil::get_function_parameters(ast, fn_node);
    let mut param_names: Vec<JsString> = Vec::new();
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        if !param.is_name(ast) {
            return None;
        }
        let s = param.get_string_ref(ast);
        if s.is_empty() || s == args_js || s == this_js || param_names.iter().any(|x| x == s) {
            return None;
        }
        param_names.push(s.clone());
        p = param.get_next(ast);
    }

    let body = NodeUtil::get_function_body(ast, fn_node);
    if !body.is_block(ast) || body.is_synthetic_block(ast) {
        return None;
    }

    struct BodyCheck<'a> {
        ast: &'a Ast,
        args_js: &'a JsString,
        this_js: &'a JsString,
        param_names: &'a [JsString],
        body_local_names: Vec<JsString>,
        has_this: bool,
        has_var_or_let: bool,
        return_count: usize,
    }
    impl BodyCheck<'_> {
        fn record_local(&mut self, name_node: NodeId) -> bool {
            if !name_node.is_name(self.ast) {
                return false;
            }
            let s = name_node.get_string_ref(self.ast);
            if s.is_empty()
                || s == self.args_js
                || s == self.this_js
                || self.param_names.iter().any(|x| x == s)
            {
                return false;
            }
            if !self.body_local_names.iter().any(|x| x == s) {
                self.body_local_names.push(s.clone());
            }
            true
        }

        fn check(&mut self, n: NodeId, in_nested_block_scope: bool) -> bool {
            let ast = self.ast;
            match n.get_token(ast) {
                Token::LABEL
                | Token::FUNCTION
                | Token::CLASS
                | Token::CATCH
                | Token::IMPORT
                | Token::EXPORT
                | Token::IMPORT_STAR => return false,
                Token::THIS => {
                    self.has_this = true;
                    return true;
                }
                Token::NAME => {
                    if n.get_string_ref(ast) == self.this_js {
                        self.has_this = true;
                    }
                }
                Token::RETURN => {
                    self.return_count += 1;
                }
                Token::VAR => {
                    self.has_var_or_let = true;
                    let mut c = n.get_first_child(ast);
                    while let Some(child) = c {
                        if !self.record_local(child) {
                            return false;
                        }
                        if let Some(init) = child.get_first_child(ast)
                            && !self.check(init, in_nested_block_scope)
                        {
                            return false;
                        }
                        c = child.get_next(ast);
                    }
                    return true;
                }
                Token::LET | Token::CONST => {
                    if in_nested_block_scope {
                        return false;
                    }
                    if n.is_let(ast) {
                        self.has_var_or_let = true;
                    }
                    let mut c = n.get_first_child(ast);
                    while let Some(child) = c {
                        if !self.record_local(child) {
                            return false;
                        }
                        if let Some(init) = child.get_first_child(ast)
                            && !self.check(init, in_nested_block_scope)
                        {
                            return false;
                        }
                        c = child.get_next(ast);
                    }
                    return true;
                }
                Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY => {
                    let mut c = n.get_first_child(ast);
                    while let Some(child) = c {
                        if !self.check(child, true) {
                            return false;
                        }
                        c = child.get_next(ast);
                    }
                    return true;
                }
                _ => {}
            }
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                if !self.check(child, in_nested_block_scope) {
                    return false;
                }
                c = child.get_next(ast);
            }
            true
        }
    }

    let mut checker = BodyCheck {
        ast,
        args_js,
        this_js,
        param_names: &param_names,
        body_local_names: Vec::new(),
        has_this: false,
        has_var_or_let: false,
        return_count: 0,
    };
    let mut stmt = body.get_first_child(ast);
    while let Some(s) = stmt {
        if !checker.check(s, false) {
            return None;
        }
        stmt = s.get_next(ast);
    }

    let BodyCheck {
        body_local_names,
        has_this,
        has_var_or_let,
        return_count,
        ..
    } = checker;
    Some(SimpleBlockFnAnalysis {
        param_names,
        body_local_names,
        has_this,
        has_var_or_let,
        return_count,
    })
}

fn inline_rename_unique(
    convention: &dyn CodingConvention,
    id_supplier: &(dyn Fn() -> String + Send + Sync),
    name: &JsString,
) -> JsString {
    if name.is_empty() {
        return name.clone();
    }
    let sep = &*UNIQUE_SEP_JS;
    let mut base = name.clone();
    if base.index_of(sep) >= 0 {
        base = base.substring(0, base.last_index_of(sep) as usize);
    }
    if convention.is_exported_name(&base) {
        base = JSCOMPILER_PREFIX_JS.concat(&base);
    }
    base.concat(sep)
        .concat(&INLINE_PREFIX_JS)
        .concat(&JsString::from(id_supplier()))
}

#[inline]
fn apply_inline_rename(ast: &mut Ast, n: NodeId, new_name: JsString, strip_const: bool) {
    if strip_const {
        n.put_boolean_prop(ast, Prop::IS_CONSTANT_NAME, false);
        if let Some(js_doc_info_node) = NodeUtil::get_best_jsdoc_info_node(ast, n)
            && let Some(info) = js_doc_info_node.get_jsdoc_info(ast)
        {
            let mut builder = JSDocInfoBuilder::copy_from(&info);
            builder.record_mutable();
            let info = builder.build();
            js_doc_info_node.set_jsdoc_info(ast, info);
        }
    }
    n.set_string(ast, new_name);
}

fn rename_inline_names_slice(
    ast: &mut Ast,
    n: NodeId,
    pairs: &[(JsString, JsString)],
    mask: u64,
    strip_const: bool,
) {
    let mut c = n.get_first_child(ast);
    while let Some(child) = c {
        rename_inline_names_slice(ast, child, pairs, mask, strip_const);
        c = child.get_next(ast);
    }
    if n.is_name(ast) {
        let s = n.get_string_ref(ast);
        if (mask & (1u64 << (s.hash_bits_u32() & 63))) != 0 {
            let mut found = None;
            for (old, new) in pairs {
                if old == s {
                    found = Some(new.clone());
                    break;
                }
            }
            if let Some(new_name) = found {
                apply_inline_rename(ast, n, new_name, strip_const);
            }
        }
    }
}

fn rename_inline_names_map(
    ast: &mut Ast,
    n: NodeId,
    map: &LookupMap<JsString, JsString>,
    mask: u64,
    strip_const: bool,
) {
    let mut c = n.get_first_child(ast);
    while let Some(child) = c {
        rename_inline_names_map(ast, child, map, mask, strip_const);
        c = child.get_next(ast);
    }
    if n.is_name(ast) {
        let s = n.get_string_ref(ast);
        if (mask & (1u64 << (s.hash_bits_u32() & 63))) != 0
            && let Some(new_name) = map.get(s).cloned()
        {
            apply_inline_rename(ast, n, new_name, strip_const);
        }
    }
}

fn fast_get_label_name_for_function(
    fn_name: &JsString,
    safe_name_id_supplier: &(dyn Fn() -> String + Send + Sync),
) -> String {
    if fn_name.is_empty() {
        format!("JSCompiler_inline_label_anon_{}", safe_name_id_supplier())
    } else {
        format!(
            "JSCompiler_inline_label_{}_{}",
            fn_name,
            safe_name_id_supplier()
        )
    }
}

fn fast_fix_uninitialized_var_declarations(
    ast: &mut Ast,
    n: NodeId,
    containing_block: NodeId,
    in_loop: bool,
) {
    if n.is_function(ast) {
        return;
    }
    if NodeUtil::is_loop_structure(ast, n) {
        if let Some(body) = NodeUtil::get_loop_code_block(ast, n) {
            fast_fix_uninitialized_var_declarations(ast, body, containing_block, true);
        }
        if n.is_vanilla_for(ast)
            && let Some(init) = n.get_first_child(ast)
            && !init.is_empty(ast)
        {
            fast_fix_uninitialized_var_declarations(ast, init, containing_block, true);
        }
        return;
    }
    if in_loop && n.is_var(ast) && n.has_one_child(ast) {
        let name = n.get_first_child(ast).unwrap();
        let src_location = name;
        let parent = n.get_parent(ast);
        let name_clone = name.clone_node(ast).set_jsdoc_info(ast, None);
        let hoisted_var = IR::var(ast, name_clone).srcref(ast, n);
        let undefined = NodeUtil::new_undefined_node(ast, Some(src_location));
        hoisted_var
            .get_first_child(ast)
            .unwrap()
            .add_child_to_back(ast, undefined);
        containing_block.add_child_to_front(ast, hoisted_var);

        if name.has_children(ast) {
            let value = name.remove_first_child(ast).unwrap();
            let detached_name = name.detach(ast);
            let assign = IR::assign(ast, detached_name, value).srcref(ast, n);
            if let Some(parent) = parent
                && parent.is_vanilla_for(ast)
                && parent.get_first_child(ast) == Some(n)
            {
                n.replace_with(ast, assign);
            } else {
                let expr = NodeUtil::new_expr(ast, assign);
                n.replace_with(ast, expr);
            }
        } else if let Some(parent) = parent
            && parent.is_vanilla_for(ast)
            && parent.get_first_child(ast) == Some(n)
        {
            let empty = IR::empty(ast);
            n.replace_with(ast, empty);
        } else {
            n.detach(ast);
        }
        return;
    }
    if !in_loop && (n.is_var(ast) || n.is_let(ast)) && n.has_one_child(ast) {
        let name = n.get_first_child(ast).unwrap();
        if !name.has_children(ast) {
            let src_location = name;
            let undefined_node = NodeUtil::new_undefined_node(ast, Some(src_location));
            name.add_child_to_back(ast, undefined_node);
            let parent = n.get_parent(ast);
            if let Some(parent) = parent
                && parent.is_vanilla_for(ast)
                && parent.get_first_child(ast) == Some(n)
            {
                let empty = IR::empty(ast);
                n.replace_with(ast, empty);
            } else {
                n.detach(ast);
            }
            containing_block.add_child_to_front(ast, n);
        }
        return;
    }
    let mut c = n.get_first_child(ast);
    while let Some(current) = c {
        fast_fix_uninitialized_var_declarations(ast, current, containing_block, in_loop);
        c = current.get_next(ast);
    }
}

fn fast_create_assign_statement_node(ast: &mut Ast, name: &JsString, expression: NodeId) -> NodeId {
    let name_node = IR::name(ast, name.clone());
    let assign = IR::assign(ast, name_node, expression);
    NodeUtil::new_expr(ast, assign)
}

fn fast_get_replacement_return_statement(
    ast: &mut Ast,
    node: NodeId,
    result_name: Option<&JsString>,
) -> Option<NodeId> {
    let ret_val = if node.has_children(ast) {
        Some(node.get_first_child(ast).unwrap().clone_tree(ast))
    } else {
        None
    };
    match result_name {
        None => ret_val.map(|v| NodeUtil::new_expr(ast, v)),
        Some(result_name) => {
            let ret_val = ret_val.unwrap_or_else(|| NodeUtil::new_undefined_node(ast, Some(node)));
            Some(fast_create_assign_statement_node(ast, result_name, ret_val))
        }
    }
}

fn fast_replace_return_with_break(
    ast: &mut Ast,
    mut current: NodeId,
    parent: Option<NodeId>,
    result_name: Option<&JsString>,
    label_name: &str,
) -> NodeId {
    if current.is_function(ast) || current.is_expr_result(ast) {
        return current;
    }
    if current.is_return(ast) {
        check_state!(NodeUtil::is_statement_block(ast, parent.unwrap()));
        let result_node = fast_get_replacement_return_statement(ast, current, result_name);
        let label = IR::label_name(ast, label_name);
        let break_node = IR::break_node_with_label(ast, label);
        break_node.srcref_tree_if_missing(ast, current);
        current.replace_with(ast, break_node);
        if let Some(result_node) = result_node {
            result_node.srcref_tree_if_missing(ast, current);
            result_node.insert_before(ast, break_node);
        }
        current = break_node;
    } else {
        let mut c = current.get_first_child(ast);
        while let Some(child) = c {
            let child =
                fast_replace_return_with_break(ast, child, Some(current), result_name, label_name);
            c = child.get_next(ast);
        }
    }
    current
}

fn fast_replace_returns(
    ast: &mut Ast,
    block: NodeId,
    mut return_count: usize,
    result_name: Option<&JsString>,
    label_name: &str,
    result_must_be_set: bool,
) -> NodeId {
    let mut root = block;
    let mut has_return_at_exit = false;
    if return_count > 0 {
        has_return_at_exit = block.get_last_child(ast).unwrap().is_return(ast);
        if has_return_at_exit {
            let ret = block.get_last_child(ast).unwrap();
            match fast_get_replacement_return_statement(ast, ret, result_name) {
                None => {
                    ret.detach(ast);
                }
                Some(result_node) => {
                    result_node.srcref_tree_if_missing(ast, ret);
                    ret.replace_with(ast, result_node);
                }
            }
            return_count -= 1;
        }
        if return_count > 0 {
            fast_replace_return_with_break(ast, block, None, result_name, label_name);
            let name = IR::label_name(ast, label_name).srcref(ast, block);
            let label = IR::label(ast, name, block).srcref(ast, block);
            let new_root = IR::block(ast).srcref(ast, block);
            new_root.add_child_to_back(ast, label);
            root = new_root;
        }
    }
    if result_must_be_set
        && !has_return_at_exit
        && let Some(result_name) = result_name
    {
        check_argument!(block.is_block(ast));
        let ret_val = NodeUtil::new_undefined_node(ast, Some(block));
        let result_node = fast_create_assign_statement_node(ast, result_name, ret_val);
        result_node.srcref_tree_if_missing(ast, block);
        block.add_child_to_back(ast, result_node);
    }
    root
}

fn normalize_inline_id(s: &str) -> String {
    for prefix in [
        "$jscomp$inline_",
        "JSCompiler_inline_this_",
        "JSCompiler_inline_anon_param_",
    ] {
        if let Some(pos) = s.find(prefix) {
            return format!("{}{}<ID>", &s[..pos], prefix);
        }
    }
    if let Some(pos) = s.find("JSCompiler_inline_label_")
        && let Some(last_under) = s.rfind('_')
        && last_under >= pos + "JSCompiler_inline_label_".len()
    {
        return format!("{}_<ID>", &s[..last_under]);
    }
    s.to_string()
}

fn assert_blocks_match_modulo_inline_ids(ast: &Ast, ref_n: NodeId, fast_n: NodeId) {
    assert_eq!(
        ref_n.get_token(ast),
        fast_n.get_token(ast),
        "CLOSURE_RS_FAST_BLOCK_INLINE=verify: token mismatch:\nref={}\nfast={}",
        ref_n.to_string_tree(ast),
        fast_n.to_string_tree(ast)
    );
    assert_eq!(
        ref_n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME),
        fast_n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME),
        "CLOSURE_RS_FAST_BLOCK_INLINE=verify: IS_CONSTANT_NAME mismatch on {}",
        ref_n.to_string(ast)
    );
    if ref_n.is_name(ast) || ref_n.is_label_name(ast) {
        let rs = normalize_inline_id(&ref_n.get_string_ref(ast).to_string_lossy());
        let fs = normalize_inline_id(&fast_n.get_string_ref(ast).to_string_lossy());
        assert_eq!(
            rs,
            fs,
            "CLOSURE_RS_FAST_BLOCK_INLINE=verify: name mismatch:\nref={}\nfast={}",
            ref_n.to_string_tree(ast),
            fast_n.to_string_tree(ast)
        );
    }
    let mut rc = ref_n.get_first_child(ast);
    let mut fc = fast_n.get_first_child(ast);
    while let (Some(r), Some(f)) = (rc, fc) {
        assert_blocks_match_modulo_inline_ids(ast, r, f);
        rc = r.get_next(ast);
        fc = f.get_next(ast);
    }
    assert!(
        rc.is_none() && fc.is_none(),
        "CLOSURE_RS_FAST_BLOCK_INLINE=verify: child count mismatch:\nref={}\nfast={}",
        ref_n.to_string_tree(ast),
        fast_n.to_string_tree(ast)
    );
}

#[inline]
fn eval_interned_js() -> &'static JsString {
    static EVAL: std::sync::OnceLock<JsString> = std::sync::OnceLock::new();
    EVAL.get_or_init(|| closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get("eval"))
}

#[inline]
fn arguments_interned_js() -> &'static JsString {
    static ARGS: std::sync::OnceLock<JsString> = std::sync::OnceLock::new();
    ARGS.get_or_init(|| closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get("arguments"))
}

/// Rust-only (performance divergence): `NodeUtil::has(ast, fn_node, NAME("eval"), !FUNCTION ||
/// n == fn_node)`, reading only the tree links of the nodes that are neither names nor functions.
pub(crate) fn references_eval_fast(ast: &Ast, fn_node: NodeId) -> bool {
    static NAMES_AND_FUNCTIONS: TokenSet = TokenSet::of(&[Token::NAME, Token::FUNCTION]);
    let eval_js = eval_interned_js();
    let mut found = false;
    fn_node.skim_subtree(ast, &NAMES_AND_FUNCTIONS, |n, token| {
        if token == Token::FUNCTION {
            return n == fn_node;
        }
        found = found || n.get_string_ref(ast) == eval_js;
        !found
    });
    found
}
