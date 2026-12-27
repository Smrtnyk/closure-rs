/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/VariableReferenceCheck.java.

//! Port of `VariableReferenceCheck.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_scope::ImplicitVar;
use crate::basic_block::BasicBlock;
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_group::DiagnosticGroup;
use crate::diagnostic_type::DiagnosticType;
use crate::infer_consts::HandoffBuilder;
use crate::js_error::JSError;
use crate::node_traversal::{AbstractShallowCallback, Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::parallel_parse::ParallelAnalysisMode;
use crate::reference::Reference;
use crate::reference_collector::{Behavior, ReferenceCollector, VRC_PARALLEL_LEAF_MODE};
use crate::reference_map::ReferenceMap;
use crate::scope::ScopeId;
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use crate::var_check::{VAR_MULTIPLY_DECLARED_ERROR, VarCheck};
use closure_rhino::fast_hash::{IndexSet, LookupMap};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::qualified_name::QualifiedName;
use closure_rhino::token::Token;
use std::rc::Rc;
use std::sync::LazyLock;

// port: VariableReferenceCheck#EARLY_REFERENCE
pub static EARLY_REFERENCE: DiagnosticType = DiagnosticType::warning(
    "JSC_REFERENCE_BEFORE_DECLARE",
    "Variable referenced before declaration: {0}",
);

// port: VariableReferenceCheck#EARLY_EXPORTS_REFERENCE
pub static EARLY_EXPORTS_REFERENCE: DiagnosticType = DiagnosticType::error(
    "JSC_EXPORTS_REFERENCE_BEFORE_ASSIGN",
    "Illegal reference to `exports` before assignment `exports = ...`",
);

// port: VariableReferenceCheck#REDECLARED_VARIABLE
pub static REDECLARED_VARIABLE: DiagnosticType =
    DiagnosticType::warning("JSC_REDECLARED_VARIABLE", "Redeclared variable: {0}");

// port: VariableReferenceCheck#EARLY_REFERENCE_ERROR
pub static EARLY_REFERENCE_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_REFERENCE_BEFORE_DECLARE_ERROR",
    "Illegal variable reference before declaration: {0}",
);

// port: VariableReferenceCheck#ILLEGAL_PRIVATE_MEMBER_ASSIGNMENT
pub static ILLEGAL_PRIVATE_MEMBER_ASSIGNMENT: DiagnosticType = DiagnosticType::error(
    "JSC_ILLEGAL_PRIVATE_MEMBER_ASSIGNMENT",
    "Invalid assignment to private member ''{0}''. Private methods and getter-only private accessors cannot be assigned.",
);

// port: VariableReferenceCheck#REASSIGNED_CONSTANT
pub static REASSIGNED_CONSTANT: DiagnosticType =
    DiagnosticType::error("JSC_REASSIGNED_CONSTANT", "Constant reassigned: {0}");

// port: VariableReferenceCheck#REDECLARED_VARIABLE_ERROR
pub static REDECLARED_VARIABLE_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_REDECLARED_VARIABLE_ERROR",
    "Illegal redeclared variable: {0}",
);

// port: VariableReferenceCheck#DECLARATION_NOT_DIRECTLY_IN_BLOCK
pub static DECLARATION_NOT_DIRECTLY_IN_BLOCK: DiagnosticType = DiagnosticType::error(
    "JSC_DECLARATION_NOT_DIRECTLY_IN_BLOCK",
    "Block-scoped declaration not directly within block: {0}",
);

// port: VariableReferenceCheck#UNUSED_LOCAL_ASSIGNMENT
pub static UNUSED_LOCAL_ASSIGNMENT: DiagnosticType = DiagnosticType::disabled(
    "JSC_UNUSED_LOCAL_ASSIGNMENT",
    "Value assigned to local variable {0} is never read",
);

// port: VariableReferenceCheck#GOOG_REQUIRE
static GOOG_REQUIRE: LazyLock<QualifiedName> = LazyLock::new(|| QualifiedName::of("goog.require"));
// port: VariableReferenceCheck#GOOG_REQUIRE_TYPE
static GOOG_REQUIRE_TYPE: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.requireType"));
// port: VariableReferenceCheck#GOOG_FORWARD_DECLARE
static GOOG_FORWARD_DECLARE: LazyLock<QualifiedName> =
    LazyLock::new(|| QualifiedName::of("goog.forwardDeclare"));

// These types do not permit a block-scoped declaration inside them without an explicit block.
// e.g. if (b) let x;
// This list omits Token.LABEL intentionally. It's handled differently in IRFactory.
// port: VariableReferenceCheck#BLOCKLESS_DECLARATION_FORBIDDEN_STATEMENTS
pub(crate) const BLOCKLESS_DECLARATION_FORBIDDEN_STATEMENTS: [Token; 6] = [
    Token::IF,
    Token::FOR,
    Token::FOR_IN,
    Token::FOR_OF,
    Token::FOR_AWAIT_OF,
    Token::WHILE,
];

// port: VariableReferenceCheck#GOOG_SCOPE
static GOOG_SCOPE: LazyLock<QualifiedName> = LazyLock::new(|| QualifiedName::of("goog.scope"));

/// Checks variables to see if they are referenced before their declaration, or if they are
/// redeclared in a way that is suspicious (i.e. not dictated by control structures). This is a
/// more aggressive version of `VarCheck`, but it lacks the cross-chunk checks.
pub struct VariableReferenceCheck {
    check_unused_locals: bool,

    // NOTE(nicksantos): It's a lot faster to use a shared Set that
    // we clear after each method call, because the Set never gets too big.
    // (A LinkedHashSet of BasicBlock, which has identity equality.)
    blocks_with_declarations: Vec<Rc<BasicBlock>>,

    /// Rust-only (performance divergence): see `ReferenceCheckingBehavior::bundled_scripts`.
    skip_bundled_externs: bool,
    /// Rust-only: how many bundled extern scripts the last `process` left out.
    skipped_bundled_scripts: usize,
}

/// Rust-only: `CLOSURE_RS_BUNDLED_EXTERN_SKIPS=off` traverses the unchanged bundled externs in
/// VariableReferenceCheck as Java does.
pub(crate) static SKIP_BUNDLED_EXTERNS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_BUNDLED_EXTERN_SKIPS").as_deref() != Ok("off"));

impl VariableReferenceCheck {
    // port: VariableReferenceCheck#VariableReferenceCheck
    pub fn new(compiler: &AbstractCompiler) -> Self {
        let check_unused_locals = compiler
            .get_options()
            .enables(&DiagnosticGroup::for_type(&UNUSED_LOCAL_ASSIGNMENT));
        Self {
            check_unused_locals,
            blocks_with_declarations: Vec::new(),
            skip_bundled_externs: *SKIP_BUNDLED_EXTERNS,
            skipped_bundled_scripts: 0,
        }
    }

    /// Rust-only: how many bundled extern scripts the last `process` left out.
    pub fn skipped_bundled_scripts(&self) -> usize {
        self.skipped_bundled_scripts
    }

    /// Rust-only: whether `process` may leave out the original statements of the bundled
    /// externs (on by default).
    pub fn set_skip_bundled_externs(&mut self, skip: bool) {
        self.skip_bundled_externs = skip;
    }

    /// `blocksWithDeclarations.add(block)`: LinkedHashSet insertion by identity.
    fn add_block_with_declaration(&mut self, block: &Rc<BasicBlock>) {
        if !self
            .blocks_with_declarations
            .iter()
            .any(|b| Rc::ptr_eq(b, block))
        {
            self.blocks_with_declarations.push(block.clone());
        }
    }

    /// Returns the reference to the hoisted function, if the variable is one (its index in
    /// `references`: Java compares the Reference objects by identity).
    // port: VariableReferenceCheck#lookForHoistedFunction
    fn look_for_hoisted_function(&mut self, ast: &Ast, references: &[Reference]) -> Option<usize> {
        for (i, reference) in references.iter().enumerate() {
            if reference.is_hoisted_function(ast) {
                self.add_block_with_declaration(reference.get_basic_block().unwrap());
                return Some(i);
            }
        }
        None
    }

    // port: VariableReferenceCheck#checkBlocklessDeclaration
    fn check_blockless_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        reference: &Reference,
        reference_node: NodeId,
    ) {
        // Rust-only (performance divergence): check the O(1) `added_block` flag before
        // `is_var_declaration` (which walks up parent pointers).
        let grandparent = reference.get_grandparent(compiler).unwrap();
        if grandparent.is_added_block(compiler)
            && !reference.is_var_declaration(compiler)
            && BLOCKLESS_DECLARATION_FORBIDDEN_STATEMENTS.contains(
                &grandparent
                    .get_parent(compiler)
                    .unwrap()
                    .get_token(compiler),
            )
        {
            let name = v.get_name(compiler).to_string();
            let error = JSError::make(
                compiler,
                reference_node,
                &DECLARATION_NOT_DIRECTLY_IN_BLOCK,
                &[&name],
            );
            compiler.report(error);
        }
    }

    /// Returns if a redeclaration error has been found.
    // port: VariableReferenceCheck#checkRedeclaration
    fn check_redeclaration(
        &self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        reference: &Reference,
        reference_node: NodeId,
        hoisted_fn: Option<&Reference>,
        basic_block: &BasicBlock,
    ) -> bool {
        let v_parent_node = v.get_parent_node(compiler);
        let let_const_shadows_var = v_parent_node.unwrap().is_var(compiler)
            && (reference.is_let_declaration(compiler) || reference.is_const_declaration(compiler));
        let is_var_node_same_as_reference_node = v.get_node(compiler) == Some(reference.get_node());
        // We disallow redeclaration of caught exceptions
        let shadow_catch_var =
            v_parent_node.unwrap().is_catch(compiler) && !is_var_node_same_as_reference_node;

        if self.is_redeclaration(basic_block)
            && !VarCheck::has_duplicate_declaration_suppression(
                compiler,
                reference_node,
                v.get_name_node(compiler).unwrap(),
            )
        {
            let diagnostic_type: &'static DiagnosticType;
            let mut warning_node = reference_node;
            let shadow_param = v.is_param(compiler)
                // TODOO - lharker: this won't handle destructuring block scoped declarations. Is
                // this an actual bug?
                && NodeUtil::is_block_scoped_declaration(
                    compiler,
                    reference_node.get_parent(compiler).unwrap(),
                )
                && Some(v.get_scope(compiler))
                    == reference.get_scope().unwrap().get_parent(compiler);

            let is_function_decl = v_parent_node.is_some_and(|parent_node| {
                parent_node.is_function(compiler)
                    && parent_node.get_first_child(compiler) == Some(reference_node)
            });

            if v.is_let(compiler)
                || v.is_const(compiler)
                || v.is_class(compiler)
                || let_const_shadows_var
                || shadow_catch_var
                || shadow_param
                || v.is_import(compiler)
                || is_function_decl
            {
                // These cases are all hard errors that violate ES6 semantics
                diagnostic_type = &REDECLARED_VARIABLE_ERROR;
            } else if reference
                .get_node()
                .get_parent(compiler)
                .unwrap()
                .is_catch(compiler)
            {
                return false;
            } else {
                // These diagnostics are for valid, but suspicious, code, and are suppressible.
                // For vars defined in the global scope, give the same error as VarCheck
                diagnostic_type = if v.get_scope(compiler).is_global(compiler) {
                    &VAR_MULTIPLY_DECLARED_ERROR
                } else {
                    &REDECLARED_VARIABLE
                };
                // Since we skip hoisted functions, we would have the wrong warning node in cases
                // where the redeclaration is a function declaration. Check for that case.
                if is_var_node_same_as_reference_node
                    && let Some(hoisted_fn) = hoisted_fn
                    && v.get_name(compiler) == hoisted_fn.get_node().get_string(compiler)
                {
                    warning_node = hoisted_fn.get_node();
                }
            }
            let name = v.get_name(compiler).to_string();
            let location = Self::location_of(compiler, v.get_node(compiler));
            let error = JSError::make(compiler, warning_node, diagnostic_type, &[&name, &location]);
            compiler.report(error);
            return true;
        }

        if (let_const_shadows_var || shadow_catch_var)
            && Some(v.get_scope(compiler)) == reference.get_scope()
        {
            let name = v.get_name(compiler).to_string();
            let error = JSError::make(
                compiler,
                reference_node,
                &REDECLARED_VARIABLE_ERROR,
                &[&name],
            );
            compiler.report(error);
            return true;
        }

        false
    }

    /// Returns whether the given block executes after any known declarations of the variable
    /// being visited.
    // port: VariableReferenceCheck#isRedeclaration
    fn is_redeclaration(&self, new_declaration: &BasicBlock) -> bool {
        for previous_declaration in &self.blocks_with_declarations {
            if previous_declaration.provably_executes_before(new_declaration) {
                return true;
            }
        }
        false
    }

    // port: VariableReferenceCheck#locationOf
    pub(crate) fn location_of(ast: &Ast, n: Option<NodeId>) -> String {
        match n {
            None => "<unknown>".to_string(),
            Some(n) => n.get_location(ast),
        }
    }

    /// Returns if an early reference has been found.
    // port: VariableReferenceCheck#checkEarlyReference
    fn check_early_reference(
        compiler: &mut AbstractCompiler,
        v: VarId,
        reference: &Reference,
        reference_node: NodeId,
    ) -> bool {
        // Don't check the order of references in externs files.
        if reference_node.is_from_externs(compiler) || v.is_implicit_goog_namespace(compiler) {
            return false;
        }
        // Special case to deal with var goog = goog || {}. Note that
        // let x = x || {} is illegal, just like var y = x || {}; let x = y;
        if v.is_var(compiler) {
            let mut curr = reference.get_parent(compiler);
            while curr.is_or(compiler)
                && curr.get_parent(compiler).unwrap().get_first_child(compiler) == Some(curr)
            {
                curr = curr.get_parent(compiler).unwrap();
            }
            if curr.is_name(compiler) && curr.get_string(compiler) == v.get_name(compiler) {
                return false;
            }
        }

        // RHS of public fields are not early references
        let reference_scope_root = reference.get_scope().unwrap().get_root_node(compiler);
        if reference_scope_root.is_member_field_def(compiler)
            && !reference_scope_root.is_static_member(compiler)
        {
            return false;
        }

        // Only generate warnings for early references in the same function scope/global scope in
        // order to deal with possible forward declarations and recursion
        // e.g. don't warn on:
        //   function f() { return x; } f(); let x = 5;
        // We don't track where `f` is called, just where it's defined, and don't want to warn for
        //     function f() { return x; } let x = 5; f();
        // TODO(moz): See if we can remove the bypass for "goog"
        if reference
            .get_scope()
            .unwrap()
            .has_same_container_scope(compiler, v.get_scope(compiler))
            && v.get_name(compiler) != "goog"
        {
            let diagnostic_type: &'static DiagnosticType = if v.is_goog_module_exports(compiler) {
                &EARLY_EXPORTS_REFERENCE
            } else if v.is_let(compiler)
                || v.is_const(compiler)
                || v.is_class(compiler)
                || v.is_param(compiler)
            {
                &EARLY_REFERENCE_ERROR
            } else {
                &EARLY_REFERENCE
            };
            let name = v.get_name(compiler).to_string();
            let error = JSError::make(compiler, reference.get_node(), diagnostic_type, &[&name]);
            compiler.report(error);
            return true;
        }

        false
    }

    // Only check for unused local if not in a goog.scope function.
    // TODO(tbreisacher): Consider moving UNUSED_LOCAL_ASSIGNMENT into its own check pass, so
    // that we can run it after goog.scope processing, and get rid of the inGoogScope check.
    // port: VariableReferenceCheck#checkForUnusedLocalVar
    fn check_for_unused_local_var(
        compiler: &mut AbstractCompiler,
        v: VarId,
        unused_assignment: &Reference,
    ) {
        if !v.is_local(compiler) {
            return;
        }
        let js_doc = NodeUtil::get_best_jsdoc_info(compiler, unused_assignment.get_node());
        if js_doc.is_some_and(|js_doc| js_doc.has_typedef_type()) {
            return;
        }

        let mut in_goog_scope = false;
        let s = v.get_scope(compiler);
        if s.is_function_block_scope(compiler) {
            let function = s.get_root_node(compiler).get_parent(compiler).unwrap();
            let callee = function.get_previous(compiler);
            in_goog_scope = callee.is_some_and(|callee| GOOG_SCOPE.matches(compiler, callee));
        }

        if in_goog_scope {
            // No warning.
            return;
        }

        if s.is_module_scope(compiler) {
            let statement =
                NodeUtil::get_enclosing_statement(compiler, v.get_node(compiler).unwrap());
            if NodeUtil::is_name_declaration(compiler, statement) {
                let statement = statement.unwrap();
                let lhs = statement.get_first_child(compiler).unwrap();
                let rhs = lhs.get_first_child(compiler);
                if let Some(rhs) = rhs
                    && (NodeUtil::is_call_to_qualified_name(compiler, rhs, &GOOG_FORWARD_DECLARE)
                        || NodeUtil::is_call_to_qualified_name(compiler, rhs, &GOOG_REQUIRE_TYPE)
                        || NodeUtil::is_call_to_qualified_name(compiler, rhs, &GOOG_REQUIRE)
                        || rhs.is_qualified_name(compiler))
                {
                    // No warning. module imports will be caught by the unused-require check, and
                    // if the right side is a qualified name then this is likely an alias used in
                    // type annotations.
                    return;
                }
            }
        }

        let name = v.get_name(compiler).to_string();
        let error = JSError::make(
            compiler,
            unused_assignment.get_node(),
            &UNUSED_LOCAL_ASSIGNMENT,
            &[&name],
        );
        compiler.report(error);
    }
}

impl CompilerPass for VariableReferenceCheck {
    // port: VariableReferenceCheck#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let mut scope_creator = SyntacticScopeCreator::new();
        let skip_bundled_externs = self.skip_bundled_externs;
        self.skipped_bundled_scripts = 0;
        let mut behavior = ReferenceCheckingBehavior::new(self);
        // Rust-only (performance divergence): see `InferConstsHandoff`.
        behavior.handoff = HandoffBuilder::for_run(compiler);
        let mut collector = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
        collector.reuse_reference_sites();
        if skip_bundled_externs {
            collector.skip_bundled_extern_prefixes();
        }
        CompilerPass::process(&mut collector, compiler, externs, root);
        compiler.infer_consts_handoff = collector
            .into_behavior()
            .handoff
            .and_then(|handoff| handoff.finish(compiler, root));
        // Rust-only (performance divergence): `PrivateMemberReferenceCheck` only reports inside a
        // `CLASS_MEMBERS` node, so when the arena has never allocated `Token::CLASS_MEMBERS` the
        // traversal is a guaranteed no-op.
        if compiler.has_seen_token(Token::CLASS_MEMBERS) {
            NodeTraversal::traverse(compiler, root, &mut PrivateMemberReferenceCheck::default());
        }
    }
}

/// Rust-only: the function block whose variables are Java's `varsInFunctionBody`.
#[derive(Clone, Copy)]
enum FunctionBlock {
    Scope(ScopeId),
    /// The block of a function that `replay_vrc_leaf` checked without a scope. None of its
    /// variables has the name of a parameter.
    Leaf(NodeId),
}

impl FunctionBlock {
    fn declares(self, compiler: &AbstractCompiler, name: &JsString) -> bool {
        match self {
            Self::Scope(scope) => scope.has_own_slot(compiler, name),
            Self::Leaf(block) => block
                .children(&compiler.ast)
                .any(|n| Self::declares_in_block(&compiler.ast, n, true, name)),
        }
    }

    /// Whether the statement `n` declares `name` in the block of its function; `in_block` when it
    /// is a child of that block.
    fn declares_in_block(ast: &Ast, n: NodeId, in_block: bool, name: &JsString) -> bool {
        match n.get_token(ast) {
            Token::FUNCTION | Token::CLASS => {
                in_block && n.get_first_child(ast).unwrap().is_name(ast) && {
                    n.get_first_child(ast).unwrap().get_string_ref(ast) == name
                }
            }
            Token::VAR | Token::LET | Token::CONST => {
                let mut found = false;
                if in_block || n.is_var(ast) {
                    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                        found |= lhs.is_name(ast) && lhs.get_string_ref(ast) == name;
                    });
                }
                found
            }
            _ => n
                .children(ast)
                .any(|child| Self::declares_in_block(ast, child, false, name)),
        }
    }
}

/// Behavior that checks variables for redeclaration or early references just after they go out
/// of scope.
struct ReferenceCheckingBehavior<'a> {
    outer: &'a mut VariableReferenceCheck,
    /// Rust-only (performance divergence): what `varsInFunctionBody` has the names of. Java fills
    /// that set at the end of every function block; few functions have a parameter with a default
    /// value that is looked up in it. For a function without a block of its own, an arrow function
    /// with an expression, these are the names of the function that ended before it.
    last_function_block: Option<FunctionBlock>,
    /// Rust-only (performance divergence): the bundled extern scripts whose original statements
    /// the collector left out (`ReferenceCollector::skip_bundled_extern_prefixes`). Java checks a
    /// global var they declare with their references first: those are references from the
    /// externs, so `checkEarlyReference` passes them; the collector requires that no other script
    /// declares the var, so they are processed as they are for the bundled externs alone, where
    /// they report nothing (a test checks this with every diagnostic of this pass enabled). They
    /// leave the var declared; `hasErrors` is read only for a const var, and the bundled externs
    /// declare none (the same test checks this); the blocks they add are read only for later
    /// declarations, of which there are none. Such a var is therefore checked with the
    /// references the collector saw, starting as declared.
    bundled_scripts: IndexSet<NodeId>,
    /// Rust-only (performance divergence): memoizes whether a global `VarId` is a non-const/non-let
    /// bundled-extern variable declared in `bundled_scripts` whose non-declaration references can
    /// never trigger diagnostics or `InferConstsHandoff` entries.
    bundled_extern_var_cache: LookupMap<VarId, bool>,
    /// Rust-only (performance divergence): what the InferConsts run after this pass reads from the
    /// references (`InferConstsHandoff`).
    handoff: Option<HandoffBuilder>,
}

impl<'a> ReferenceCheckingBehavior<'a> {
    // port: VariableReferenceCheck.ReferenceCheckingBehavior#ReferenceCheckingBehavior
    fn new(outer: &'a mut VariableReferenceCheck) -> Self {
        Self {
            outer,
            last_function_block: None,
            bundled_scripts: IndexSet::default(),
            bundled_extern_var_cache: LookupMap::default(),
            handoff: None,
        }
    }

    /// Rust-only (performance divergence): whether `var` is a global extern declared in a skipped
    /// bundled extern script that is neither `const` nor `let`. Because
    /// `skippable_bundled_prefixes` verified no other script declares it at global scope, every
    /// remaining reference is a non-declaration reference that can never fire early-ref, redecl,
    /// TDZ, const-reassign, unused-local, or `InferConstsHandoff`.
    #[inline]
    fn is_skippable_bundled_extern(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        if self.bundled_scripts.is_empty() || !var.get_scope(compiler).is_global(compiler) {
            return false;
        }
        if let Some(&cached) = self.bundled_extern_var_cache.get(&var) {
            return cached;
        }
        let skippable = var.input_ref(compiler).is_some_and(|i| i.is_extern())
            && var
                .get_name_node(compiler)
                .and_then(|n| NodeUtil::get_enclosing_script(compiler, n))
                .is_some_and(|script| self.bundled_scripts.contains(&script))
            && !var.is_const(compiler)
            && !var.is_let(compiler)
            // A `var arguments` in an arrow function counts as a declaration of the extern.
            && var.get_name(compiler) != "arguments";
        self.bundled_extern_var_cache.insert(var, skippable);
        skippable
    }

    // port: VariableReferenceCheck.ReferenceCheckingBehavior#checkDefaultParam
    fn check_default_param(
        compiler: &mut AbstractCompiler,
        param: VarId,
        scope: ScopeId,
        last_function_block: Option<FunctionBlock>,
    ) {
        let default_value = param
            .get_parent_node(compiler)
            .unwrap()
            .get_second_child(compiler)
            .unwrap();
        NodeTraversal::traverse(
            compiler,
            default_value,
            /*
             * Do a shallow check since cases like: {@code
             *   function f(y = () => x, x = 5) { return y(); }
             * } is legal. We are going to miss cases like: {@code
             *   function f(y = (() => x)(), x = 5) { return y(); }
             * } but this should be rare.
             */
            &mut AbstractShallowCallback::new(
                // port: VariableReferenceCheck.ReferenceCheckingBehavior#checkDefaultParam (anonymous AbstractShallowCallback#visit)
                |t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>| {
                    if !NodeUtil::is_reference_name(t, n) {
                        return;
                    }
                    let ref_name = n.get_string(t);
                    if last_function_block
                        .is_some_and(|block| block.declares(t.get_compiler(), &ref_name))
                        && !scope.has_slot(t.get_compiler(), ref_name.clone())
                    {
                        let compiler = t.get_compiler();
                        let error = JSError::make(
                            compiler,
                            n,
                            &EARLY_REFERENCE_ERROR,
                            &[&ref_name.to_string()],
                        );
                        compiler.report(error);
                    }
                },
            ),
        );
    }

    // port: VariableReferenceCheck.ReferenceCheckingBehavior#checkShadowParam
    fn check_shadow_param(
        compiler: &mut AbstractCompiler,
        v: VarId,
        function_scope: ScopeId,
        references: &[Reference],
    ) {
        // Rust-only (performance divergence): `v` is an own variable of `function_scope`, so
        // `function_scope.get_var(v.get_name())` is always `Some(v)` — avoid the redundant hash
        // lookup and `JsString` clone on every function-scope variable.
        if v.is_param(compiler) && v.get_scope(compiler) == function_scope {
            let v_name_node = v.get_name_node(compiler);
            for r in references {
                if (r.is_var_declaration(compiler) || r.is_hoisted_function(compiler))
                    && Some(r.get_node()) != v_name_node
                {
                    let name = v.get_name(compiler);
                    let error = JSError::make(
                        compiler,
                        r.get_node(),
                        &REDECLARED_VARIABLE,
                        &[&name.to_string()],
                    );
                    compiler.report(error);
                }
            }
        }
    }

    // port: VariableReferenceCheck.ReferenceCheckingBehavior#checkGoogModuleExports
    fn check_goog_module_exports(
        compiler: &mut AbstractCompiler,
        scope: ScopeId,
        exports_var: VarId,
        reference_map: &dyn ReferenceMap,
    ) {
        // Java's Map<Var, ReferenceCollection>.get uses Var's inherited ScopedName equality (same
        // name and scope root), so the fresh implicit var finds the entry of the Var the
        // ReferenceCollector got from this scope (Rust-only: VarId equality is arena identity).
        let key = scope
            .get_own_slot(compiler, exports_var.get_name(compiler))
            .unwrap_or(exports_var);
        let references = reference_map.get_references(key);
        let Some(references) = references else {
            return;
        };
        if references.is_never_assigned(compiler) {
            return;
        }

        for reference in &references.references {
            if reference.is_lvalue(compiler) {
                break;
            }
            VariableReferenceCheck::check_early_reference(
                compiler,
                exports_var,
                reference,
                reference.get_node(),
            );
        }
    }

    /// If the variable is declared more than once in a basic block, generate a warning. Also
    /// check if a variable is used in a given scope before it is declared, which suggest a likely
    /// error. Relies on the fact that references is in parse-tree order.
    // port: VariableReferenceCheck.ReferenceCheckingBehavior#checkVar
    fn check_var(
        &mut self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        references: &[Reference],
        declared_in_skipped_script: bool,
    ) {
        self.outer.blocks_with_declarations.clear();
        let mut has_seen_declaration = declared_in_skipped_script;
        let mut has_errors = false;
        let mut is_read = false;
        let mut unused_assignment: Option<&Reference> = None;

        if declared_in_skipped_script
            && references.iter().any(|r| r.is_declaration(compiler))
            && let Some(mut block) = references[0].get_basic_block()
        {
            // `var arguments` in an arrow function, the one declaration the collector does not
            // look for: it declares again what the externs declare in the outermost block.
            while let Some(parent) = block.get_parent() {
                block = parent;
            }
            self.outer.add_block_with_declaration(block);
        }

        let hoisted_fn = self.outer.look_for_hoisted_function(compiler, references);
        if hoisted_fn.is_some() {
            has_seen_declaration = true;
        }

        let check_unused_locals = self.outer.check_unused_locals;
        let v_is_const = v.is_const(compiler);
        let v_is_let_or_const = v_is_const || v.is_let(compiler);
        let v_scope = Some(v.get_scope(compiler));
        let v_node = v.get_node(compiler);

        for (index, reference) in references.iter().enumerate() {
            if Some(index) == hoisted_fn {
                continue;
            }

            let reference_node = reference.get_node();
            let basic_block = reference.get_basic_block().unwrap();
            let is_declaration = reference.is_declaration(compiler);

            if is_declaration {
                // Checks for declarations
                has_seen_declaration = true;
                // Rust-only (performance divergence): when `blocks_with_declarations` is empty and
                // `reference_node` is `v`'s own declaring node, neither redeclaration nor
                // var/catch shadowing can trigger.
                has_errors = if self.outer.blocks_with_declarations.is_empty()
                    && v_node == Some(reference_node)
                {
                    false
                } else {
                    self.outer.check_redeclaration(
                        compiler,
                        v,
                        reference,
                        reference_node,
                        hoisted_fn.map(|i| &references[i]),
                        basic_block,
                    )
                };
                // Add the current basic block after checking redeclarations
                self.outer.add_block_with_declaration(basic_block);
                self.outer
                    .check_blockless_declaration(compiler, v, reference, reference_node);

                if check_unused_locals
                    && reference
                        .get_grandparent(compiler)
                        .unwrap()
                        .is_export(compiler)
                {
                    is_read = true;
                }
            } else {
                // Checks for references
                if !has_seen_declaration {
                    has_errors = VariableReferenceCheck::check_early_reference(
                        compiler,
                        v,
                        reference,
                        reference_node,
                    );
                }

                if !has_errors && v_is_const && reference.is_lvalue(compiler) {
                    let name = v.get_name(compiler).to_string();
                    let error =
                        JSError::make(compiler, reference_node, &REASSIGNED_CONSTANT, &[&name]);
                    compiler.report(error);
                }

                // Check for temporal dead zone of let / const declarations in for-in and for-of
                // loops
                // TODO(b/111441110): Fix this check. it causes spurious warnings on `b = a` in
                //   for (const [a, b = a] of []) {}
                if v_is_let_or_const
                    && v_scope == reference.get_scope()
                    && NodeUtil::is_enhanced_for(
                        compiler,
                        reference.get_scope().unwrap().get_root_node(compiler),
                    )
                {
                    let name = v.get_name(compiler).to_string();
                    let error =
                        JSError::make(compiler, reference_node, &EARLY_REFERENCE_ERROR, &[&name]);
                    compiler.report(error);
                }
            }

            // Rust-only (performance divergence): `unused_assignment` and `is_read` are only
            // consulted when `UNUSED_LOCAL_ASSIGNMENT` is enabled (disabled by default).
            if check_unused_locals {
                let is_assignment = is_declaration || reference.is_lvalue(compiler);
                if is_assignment {
                    let decl = &references[0];
                    let decl_node = decl.get_node();
                    let gp = decl_node.get_grandparent(compiler).unwrap();
                    let lhs_of_for_in_loop = gp.is_for_in(compiler)
                        && gp.get_first_first_child(compiler) == Some(decl_node);

                    if decl.get_scope().unwrap().is_local(compiler)
                        && (decl.is_var_declaration(compiler)
                            || decl.is_let_declaration(compiler)
                            || decl.is_const_declaration(compiler))
                        && !decl.get_node().is_from_externs(compiler)
                        && !lhs_of_for_in_loop
                    {
                        unused_assignment = Some(reference);
                    }
                    let reference_parent = reference.get_parent(compiler);
                    if (reference_parent.is_dec(compiler)
                        || reference_parent.is_inc(compiler)
                        || NodeUtil::is_compound_assignment_op(compiler, reference_parent))
                        && NodeUtil::is_expression_result_used(compiler, reference.get_node())
                    {
                        is_read = true;
                    }
                } else {
                    is_read = true;
                }
            }
        }

        if self.outer.check_unused_locals
            && let Some(unused_assignment) = unused_assignment
            && !is_read
            && !has_errors
        {
            VariableReferenceCheck::check_for_unused_local_var(compiler, v, unused_assignment);
        }
    }
}

impl Behavior for ReferenceCheckingBehavior<'_> {
    fn allows_pass_over(&self) -> bool {
        true
    }

    fn needs_variable(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        !(*VRC_PARALLEL_LEAF_MODE == ParallelAnalysisMode::On
            && self.is_skippable_bundled_extern(compiler, var))
    }

    // Rust-only (performance divergence): the scope exits report diagnostics and change no node.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    // Rust-only (performance divergence): enables parallel `&Ast` leaf-function analysis for
    // `VariableReferenceCheck` (disabled when `UNUSED_LOCAL_ASSIGNMENT` is enabled).
    fn vrc_leaf_fast_path(&self) -> Option<bool> {
        (!self.outer.check_unused_locals).then_some(self.handoff.is_some())
    }

    fn replay_vrc_leaf(
        &mut self,
        compiler: &mut AbstractCompiler,
        body: NodeId,
        diags: &[crate::reference_collector::VrcLeafDiag],
        infer_consts_decisions: &[(NodeId, bool, bool)],
    ) {
        for diag in diags {
            match diag {
                crate::reference_collector::VrcLeafDiag::Error(error) => {
                    compiler.report(error.clone());
                }
                crate::reference_collector::VrcLeafDiag::Redeclaration {
                    ref_node,
                    orig_decl,
                    diagnostic_type,
                    name,
                } => {
                    if !VarCheck::has_duplicate_declaration_suppression(
                        compiler, *ref_node, *orig_decl,
                    ) {
                        let location =
                            VariableReferenceCheck::location_of(compiler, Some(*orig_decl));
                        let error = JSError::make(
                            compiler,
                            *ref_node,
                            diagnostic_type,
                            &[name.as_str(), &location],
                        );
                        compiler.report(error);
                    }
                }
            }
        }
        if let Some(handoff) = &mut self.handoff {
            handoff.note_leaf_decisions(infer_consts_decisions);
        }
        self.last_function_block = Some(FunctionBlock::Leaf(body));
    }

    fn vrc_verify_handoff_count(&self) -> usize {
        self.handoff.as_ref().map_or(0, |h| h.noted_var_count())
    }

    fn verify_vrc_leaf(
        &self,
        compiler: &AbstractCompiler,
        diags: &[crate::reference_collector::VrcLeafDiag],
        infer_consts_decisions: &[(NodeId, bool, bool)],
        errs_before: &[JSError],
        warns_before: &[JSError],
        handoff_before: usize,
    ) {
        let mut expected_errors = Vec::new();
        let mut expected_warnings = Vec::new();
        for diag in diags {
            let error = match diag {
                crate::reference_collector::VrcLeafDiag::Error(e) => Some(e.clone()),
                crate::reference_collector::VrcLeafDiag::Redeclaration {
                    ref_node,
                    orig_decl,
                    diagnostic_type,
                    name,
                } => (!VarCheck::has_duplicate_declaration_suppression(
                    compiler, *ref_node, *orig_decl,
                ))
                .then(|| {
                    let location = VariableReferenceCheck::location_of(compiler, Some(*orig_decl));
                    JSError::make(
                        compiler,
                        *ref_node,
                        diagnostic_type,
                        &[name.as_str(), &location],
                    )
                }),
            };
            if let Some(error) = error {
                match compiler.get_error_level(&error) {
                    crate::check_level::CheckLevel::ERROR => expected_errors.push(error),
                    crate::check_level::CheckLevel::WARNING => expected_warnings.push(error),
                    crate::check_level::CheckLevel::OFF => {}
                }
            }
        }
        let compare_added = |before: &[JSError], after: &[JSError], expected: &[JSError], msg| {
            let mut actual_added: Vec<&JSError> =
                after.iter().filter(|e| !before.contains(e)).collect();
            let mut expected_added: Vec<&JSError> = Vec::new();
            for e in expected {
                if !before.contains(e) && !expected_added.contains(&e) {
                    expected_added.push(e);
                }
            }
            let cmp = |a: &&JSError, b: &&JSError| {
                (
                    a.source_name.as_deref().unwrap_or(""),
                    a.lineno,
                    a.charno,
                    a.description.as_str(),
                    a.type_.key,
                )
                    .cmp(&(
                        b.source_name.as_deref().unwrap_or(""),
                        b.lineno,
                        b.charno,
                        b.description.as_str(),
                        b.type_.key,
                    ))
            };
            actual_added.sort_by(cmp);
            expected_added.sort_by(cmp);
            assert_eq!(expected_added, actual_added, "{msg}");
        };
        compare_added(
            errs_before,
            &compiler.get_errors(),
            &expected_errors,
            "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: VariableReferenceCheck errors differ",
        );
        compare_added(
            warns_before,
            &compiler.get_warnings(),
            &expected_warnings,
            "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: VariableReferenceCheck warnings differ",
        );
        if let Some(handoff) = &self.handoff {
            let actual_decisions = handoff.decisions_since(compiler, handoff_before);
            assert_eq!(
                infer_consts_decisions,
                actual_decisions.as_slice(),
                "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: InferConstsHandoff leaf decisions differ"
            );
        }
    }

    fn skip_bundled_extern_prefixes(&mut self, scripts: &IndexSet<NodeId>) {
        self.bundled_scripts = scripts.clone();
        self.outer.skipped_bundled_scripts = scripts.len();
    }

    // port: VariableReferenceCheck.ReferenceCheckingBehavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        // Check all vars after finishing a scope
        let scope = t.get_scope();
        let compiler = t.get_compiler();
        let vars = scope.get_var_iterable(compiler);
        let is_global = scope.is_global(compiler);
        let is_function_scope = scope.get_root_node(compiler).is_function(compiler);
        let check_skipped = !self.bundled_scripts.is_empty() && is_global;
        if scope.is_function_block_scope(compiler) {
            self.last_function_block = Some(FunctionBlock::Scope(scope));
        }
        for v in vars {
            let reference_collection = reference_map.get_references(v);
            // TODO(moz): Figure out why this could be null
            if let Some(reference_collection) = reference_collection {
                if is_function_scope {
                    if v.is_default_param(compiler) {
                        Self::check_default_param(compiler, v, scope, self.last_function_block);
                    }
                    Self::check_shadow_param(compiler, v, scope, &reference_collection.references);
                }
                let declared_in_skipped_script = check_skipped
                    && v.input_ref(compiler).is_some_and(|i| i.is_extern())
                    && v.get_name_node(compiler)
                        .and_then(|n| NodeUtil::get_enclosing_script(compiler, n))
                        .is_some_and(|script| self.bundled_scripts.contains(&script));
                let verify_bundled_skip = *VRC_PARALLEL_LEAF_MODE == ParallelAnalysisMode::Verify
                    && check_skipped
                    && self.is_skippable_bundled_extern(compiler, v);
                let (errs_before, warns_before, handoff_before) = if verify_bundled_skip {
                    assert!(
                        !reference_collection.references.iter().any(|r| {
                            r.is_declaration(compiler) || r.is_hoisted_function(compiler)
                        }),
                        "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: skippable bundled-extern var {} had declaration/hoisted ref",
                        v.to_string(compiler)
                    );
                    (
                        compiler.get_errors().len(),
                        compiler.get_warnings().len(),
                        self.handoff.as_ref().map(|h| h.verify_state()),
                    )
                } else {
                    (0, 0, None)
                };
                self.check_var(
                    compiler,
                    v,
                    &reference_collection.references,
                    declared_in_skipped_script,
                );
                if let Some(handoff) = &mut self.handoff {
                    handoff.note(compiler, is_global, v, reference_collection);
                }
                if verify_bundled_skip {
                    assert_eq!(
                        (
                            compiler.get_errors().len(),
                            compiler.get_warnings().len(),
                            self.handoff.as_ref().map(|h| h.verify_state()),
                        ),
                        (errs_before, warns_before, handoff_before),
                        "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: skippable bundled-extern var {} produced diagnostics or handoff changes",
                        v.to_string(compiler)
                    );
                }
            }
        }
        if scope.has_own_implicit_slot(compiler, Some(ImplicitVar::EXPORTS)) {
            let exports_var = scope.make_implicit_var(compiler, ImplicitVar::EXPORTS);
            Self::check_goog_module_exports(compiler, scope, exports_var, reference_map);
        }
    }
}

/// Checks classes for illegal assignments to private methods and getter-only private accessors.
/// Skips scripts without `Feature::PRIVATE_ELEMENTS`.
// port: VariableReferenceCheck.PrivateMemberReferenceCheck
#[derive(Default)]
struct PrivateMemberReferenceCheck {
    // Stack of enclosing class private member scopes, innermost last. Maps each private member
    // name (including `#`) to whether it is non-writable (a private method or getter-only
    // accessor).
    non_writable_private_members_stack: Vec<Option<LookupMap<JsString, bool>>>,
}

impl Callback for PrivateMemberReferenceCheck {
    // port: VariableReferenceCheck.PrivateMemberReferenceCheck#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        if n.is_script(t) {
            let features = NodeUtil::get_feature_set_of_script(t, n);
            return features.is_none_or(|f| {
                f.contains_feature(closure_parsing::parser::feature_set::Feature::PRIVATE_ELEMENTS)
            });
        }
        if n.is_class_members(t) {
            let mut non_writable_members: Option<LookupMap<JsString, bool>> = None;
            let mut member = n.get_first_child(t);
            while let Some(m) = member {
                member = m.get_next(t);
                if !m.is_private_identifier(t) {
                    continue;
                }
                let members = non_writable_members.get_or_insert_with(LookupMap::default);
                let name = m.get_string(t);
                match m.get_token(t) {
                    Token::MEMBER_FUNCTION_DEF => {
                        members.insert(name, true);
                    }
                    // A getter-only private accessor is non-writable unless paired with a setter.
                    Token::GETTER_DEF => {
                        members.entry(name).or_insert(true);
                    }
                    // Fields and setters (including getter+setter pairs) are writable.
                    Token::SETTER_DEF | Token::MEMBER_FIELD_DEF => {
                        members.insert(name, false);
                    }
                    _ => panic!("Unexpected private class member: {}", m.to_string(t)),
                }
            }
            self.non_writable_private_members_stack
                .push(non_writable_members);
        }
        true
    }

    // port: VariableReferenceCheck.PrivateMemberReferenceCheck#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if n.is_class_members(t) {
            self.non_writable_private_members_stack.pop();
        } else if n.is_get_prop(t)
            && n.is_private_identifier(t)
            && NodeUtil::is_l_value(t, n)
            && !parent.expect("NullPointerException").is_vanilla_for(t)
        {
            for non_writable_members in self.non_writable_private_members_stack.iter().rev() {
                if let Some(map) = non_writable_members
                    && let Some(&is_non_writable) = map.get(n.get_string_ref(t))
                {
                    if is_non_writable {
                        let name = n.get_string(t).to_string();
                        let error =
                            JSError::make(t, n, &ILLEGAL_PRIVATE_MEMBER_ASSIGNMENT, &[&name]);
                        t.get_compiler().report(error);
                    }
                    break;
                }
            }
        }
    }
}
