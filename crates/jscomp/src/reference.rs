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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/Reference.java.

//! Port of `Reference.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::compiler_input::CompilerInput;
use crate::node_traversal::NodeTraversal;
use crate::node_util::NodeUtil;
use crate::scope::ScopeId;
use crate::var::VarId;
use closure_rhino::input_id::InputKey;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::static_source_file::StaticSourceFile;
use closure_rhino::token::Token;
use std::rc::Rc;

/// Represents a single declaration or reference to a variable. Note that references can only be
/// used with untyped scopes and traversals.
///
/// Java's `StaticRef` is not implemented as a trait (DESIGN: Scope/Var handles do not implement
/// the rhino static traits either); the same methods exist with the same names.
#[derive(Debug, Clone)]
pub struct Reference {
    name_node: NodeId,
    basic_block: Option<Rc<BasicBlock>>,
    scope: Option<ScopeId>,
    /// Rust-only (performance divergence): the key of Java's `inputId` (equal exactly when the ids
    /// are equal), copied instead of sharing the id's reference count per reference.
    input_id: InputKey,
}

impl Reference {
    // port: Reference#Reference(Node,NodeTraversal,BasicBlock)
    pub fn new(name_node: NodeId, t: &mut NodeTraversal<'_>, basic_block: Rc<BasicBlock>) -> Self {
        let scope = t.get_scope();
        Self::in_scope(name_node, t, basic_block, scope)
    }

    pub(crate) fn in_scope(
        name_node: NodeId,
        t: &mut NodeTraversal<'_>,
        basic_block: Rc<BasicBlock>,
        scope: ScopeId,
    ) -> Self {
        // Java: t.getInput().getInputId(); the reference keeps the id's key.
        let input_id = t.get_input_key_of_input().expect("NodeTraversal#getInput");
        Self::new_private(name_node, Some(basic_block), Some(scope), input_id)
    }

    // port: Reference#Reference(Node,BasicBlock,Scope,InputId)
    fn new_private(
        name_node: NodeId,
        basic_block: Option<Rc<BasicBlock>>,
        scope: Option<ScopeId>,
        input_id: InputKey,
    ) -> Self {
        Self {
            name_node,
            basic_block,
            scope,
            input_id,
        }
    }

    // port: Reference#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        self.name_node.to_string(ast)
    }

    /// Creates a variable reference in a given script file name, used in tests.
    // port: Reference#createRefForTest
    pub fn create_ref_for_test(ast: &mut Ast, input: &CompilerInput) -> Reference {
        Reference::new_private(
            ast.new_node(Token::NAME),
            None,
            None,
            input.get_input_id().key(),
        )
    }

    /// Makes a copy of the current reference using a new Scope instance.
    // port: Reference#cloneWithNewScope
    pub fn clone_with_new_scope(&self, new_scope: ScopeId) -> Reference {
        Reference::new_private(
            self.name_node,
            self.basic_block.clone(),
            Some(new_scope),
            self.input_id,
        )
    }

    // port: Reference#getSymbol
    pub fn get_symbol(&self, compiler: &mut AbstractCompiler) -> Option<VarId> {
        let name = self.name_node.get_string(compiler);
        self.scope
            .expect("Reference#getSymbol")
            .get_var(compiler, name)
    }

    // port: Reference#getNode
    pub fn get_node(&self) -> NodeId {
        self.name_node
    }

    // port: Reference#getInputId
    /// Rust-only: Java returns the `InputId`; its key compares the same (see `InputKey`).
    pub fn get_input_id(&self) -> InputKey {
        self.input_id
    }

    // port: Reference#getSourceFile
    pub fn get_source_file(&self, ast: &Ast) -> Option<std::sync::Arc<dyn StaticSourceFile>> {
        self.name_node.get_static_source_file(ast)
    }

    // port: Reference#isDeclaration
    pub fn is_declaration(&self, ast: &Ast) -> bool {
        Self::is_declaration_helper(ast, self.name_node)
    }

    /// Rust-only (performance divergence): declaration check on a bare `NAME` node without
    /// allocating a `Reference`.
    pub(crate) fn is_declaration_node(ast: &Ast, name_node: NodeId) -> bool {
        Self::is_declaration_helper(ast, name_node)
    }

    // port: Reference#isDeclarationHelper
    #[inline]
    fn is_declaration_helper(ast: &Ast, mut node: NodeId) -> bool {
        // Rust-only (performance divergence): dispatch once on `parent.get_token(ast)` so the
        // common non-declaration parents (`CALL`, `GETPROP`, `ASSIGN`, `RETURN`, etc.) return
        // `false` immediately without reading `grandparent`, `is_arrow_function`, or scanning
        // `DECLARATION_PARENTS`.
        loop {
            let parent = node.get_parent(ast).unwrap();
            match parent.get_token(ast) {
                Token::VAR
                | Token::LET
                | Token::CONST
                | Token::PARAM_LIST
                | Token::CATCH
                | Token::IMPORT => {
                    let Some(gp) = parent.get_parent(ast) else {
                        return false;
                    };
                    return !(matches!(gp.get_token(ast), Token::VAR | Token::LET | Token::CONST)
                        && Some(node) == parent.get_second_child(ast));
                }
                Token::FUNCTION => {
                    let Some(gp) = parent.get_parent(ast) else {
                        return false;
                    };
                    if matches!(gp.get_token(ast), Token::VAR | Token::LET | Token::CONST)
                        && Some(node) == parent.get_second_child(ast)
                    {
                        return false;
                    }
                    return !parent.is_arrow_function(ast)
                        || Some(node) == parent.get_first_child(ast);
                }
                Token::CLASS => {
                    return Some(node) == parent.get_first_child(ast)
                        && parent.get_parent(ast).is_some();
                }
                Token::IMPORT_SPEC => {
                    let Some(gp) = parent.get_parent(ast) else {
                        return false;
                    };
                    if matches!(gp.get_token(ast), Token::VAR | Token::LET | Token::CONST)
                        && Some(node) == parent.get_second_child(ast)
                    {
                        return false;
                    }
                    return Some(node) == parent.get_last_child(ast);
                }
                Token::DESTRUCTURING_LHS
                | Token::ARRAY_PATTERN
                | Token::OBJECT_PATTERN
                | Token::ITER_REST
                | Token::OBJECT_REST => {
                    let Some(gp) = parent.get_parent(ast) else {
                        return false;
                    };
                    if matches!(gp.get_token(ast), Token::VAR | Token::LET | Token::CONST)
                        && Some(node) == parent.get_second_child(ast)
                    {
                        return false;
                    }
                    node = parent;
                }
                Token::STRING_KEY => {
                    if parent
                        .get_parent(ast)
                        .is_some_and(|gp| gp.is_object_pattern(ast))
                    {
                        node = parent;
                    } else {
                        return false;
                    }
                }
                Token::COMPUTED_PROP => {
                    if parent
                        .get_parent(ast)
                        .is_some_and(|gp| gp.is_object_pattern(ast))
                        && Some(node) == parent.get_last_child(ast)
                    {
                        node = parent;
                    } else {
                        return false;
                    }
                }
                Token::DEFAULT_VALUE
                    if parent.get_parent(ast).is_some()
                        && Some(node) == parent.get_first_child(ast) =>
                {
                    node = parent;
                }
                _ => return false,
            }
        }
    }

    // port: Reference#isVarDeclaration
    pub fn is_var_declaration(&self, ast: &Ast) -> bool {
        self.get_parent(ast).is_var(ast)
    }

    // port: Reference#isLetDeclaration
    pub fn is_let_declaration(&self, ast: &Ast) -> bool {
        self.get_parent(ast).is_let(ast)
    }

    // port: Reference#isDotPropertyAccess
    pub fn is_dot_property_access(&self, ast: &Ast) -> bool {
        self.get_parent(ast).is_get_prop(ast)
    }

    // port: Reference#isAssignedToObjectDestructuringPattern
    pub fn is_assigned_to_object_destructuring_pattern(&self, ast: &Ast) -> bool {
        let parent = self.get_parent(ast);
        // `let { propName: varName } = ref;`
        // or
        // `({ propName: varName } = ref);`
        (parent.is_destructuring_lhs(ast) || parent.is_assign(ast))
            && parent.get_first_child(ast).unwrap().is_object_pattern(ast)
    }

    // port: Reference#isConstDeclaration
    pub fn is_const_declaration(&self, ast: &Ast) -> bool {
        self.get_parent(ast).is_const(ast)
    }

    // port: Reference#isHoistedFunction
    pub fn is_hoisted_function(&self, ast: &Ast) -> bool {
        NodeUtil::is_hoisted_function_declaration(ast, self.get_parent(ast))
    }

    /// Determines whether the variable is initialized at the declaration.
    // port: Reference#isInitializingDeclaration
    pub fn is_initializing_declaration(&self, ast: &Ast) -> bool {
        Self::is_initializing_declaration_node(ast, self.name_node)
    }

    /// Rust-only (performance divergence): initializing-declaration check on a bare `NAME` node
    /// without allocating a `Reference`.
    #[inline]
    pub(crate) fn is_initializing_declaration_node(ast: &Ast, name_node: NodeId) -> bool {
        // VAR and LET are the only types of variable declarations that may not initialize
        // their variables. Catch blocks, named functions, and parameters all do.
        let parent = name_node.get_parent(ast).unwrap();
        if name_node.has_children(ast) {
            return true;
        }
        let parent_token = parent.get_token(ast);
        parent_token != Token::VAR
            && parent_token != Token::LET
            && Self::is_declaration_helper(ast, name_node)
    }

    /// For an assignment, variable declaration, or function declaration return the assigned
    /// value, otherwise null.
    // port: Reference#getAssignedValue
    pub fn get_assigned_value(&self, ast: &Ast) -> Option<NodeId> {
        NodeUtil::get_r_value_of_l_value(ast, self.name_node)
    }

    // port: Reference#getBasicBlock
    pub fn get_basic_block(&self) -> Option<&Rc<BasicBlock>> {
        self.basic_block.as_ref()
    }

    // port: Reference#getParent
    pub fn get_parent(&self, ast: &Ast) -> NodeId {
        self.get_node().get_parent(ast).unwrap()
    }

    // port: Reference#getGrandparent
    pub fn get_grandparent(&self, ast: &Ast) -> Option<NodeId> {
        self.get_node().get_grandparent(ast)
    }

    // port: Reference#isLhsOfEnhancedForExpression
    fn is_lhs_of_enhanced_for_expression(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        NodeUtil::is_enhanced_for(ast, parent) && parent.get_first_child(ast) == Some(n)
    }

    // port: Reference#isSimpleAssignmentToName
    pub fn is_simple_assignment_to_name(&self, ast: &Ast) -> bool {
        let parent = self.get_parent(ast);
        parent.is_assign(ast) && parent.get_first_child(ast) == Some(self.name_node)
    }

    /// Returns whether the name node for this reference is an lvalue. TODO(tbreisacher): This
    /// method disagrees with NodeUtil#isLValue for "var x;" and "let x;". Consider updating it to
    /// match.
    // port: Reference#isLvalue
    pub fn is_lvalue(&self, ast: &Ast) -> bool {
        Self::is_lvalue_node(ast, self.name_node)
    }

    /// Rust-only (performance divergence): lvalue check on a bare `NAME` node without allocating a
    /// `Reference`.
    #[inline]
    pub(crate) fn is_lvalue_node(ast: &Ast, name_node: NodeId) -> bool {
        let parent = name_node.get_parent(ast).unwrap();
        let parent_type = parent.get_token(ast);
        match parent_type {
            Token::VAR | Token::LET | Token::CONST => {
                name_node.has_children(ast)
                    || Self::is_lhs_of_enhanced_for_expression(ast, name_node)
            }
            Token::DEFAULT_VALUE
            | Token::ASSIGN
            | Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_EXPONENT
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_OR
            | Token::ASSIGN_AND
            | Token::ASSIGN_COALESCE => parent.get_first_child(ast) == Some(name_node),
            Token::INC
            | Token::DEC
            | Token::CATCH
            | Token::ITER_REST
            | Token::OBJECT_REST
            | Token::PARAM_LIST => true,
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                parent.get_first_child(ast) == Some(name_node)
            }
            Token::ARRAY_PATTERN | Token::STRING_KEY | Token::COMPUTED_PROP => {
                NodeUtil::is_lhs_by_destructuring(ast, name_node)
            }
            _ => false,
        }
    }

    // port: Reference#getScope
    pub fn get_scope(&self) -> Option<ScopeId> {
        self.scope
    }
}
