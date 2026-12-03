/*
 * Copyright 2017 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/jscomp/BasicBlock.java.

//! Port of `BasicBlock.java`.

use crate::evaluation_order::EvaluationOrder;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::rc::Rc;

/// Represents a section of code that is uninterrupted by control structures (conditional or
/// iterative logic).
///
/// Java compares blocks by identity; blocks are shared as `Rc<BasicBlock>` and compared with
/// `Rc::ptr_eq`. A reference collection stays on the thread that makes it, so its blocks are
/// counted without atomic operations (crates/DESIGN.md, "Performance divergences").
#[derive(Debug)]
pub struct BasicBlock {
    parent: Option<Rc<BasicBlock>>,

    root: NodeId,

    /// Whether this block denotes a function scope.
    is_function: bool,

    /// Whether this block denotes a loop.
    is_loop: bool,

    /// Whether this block is the body of a `CASE`, which may be entered by fallthrough without
    /// executing its parent block (the `CASE` test).
    is_case_body: bool,
}

impl BasicBlock {
    /// Returns true if `n` marks the start of a new basic block under `parent`.
    // port: BasicBlock#isBlockBoundary
    pub fn is_block_boundary(ast: &Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        if let Some(parent) = parent {
            match parent.get_token(ast) {
                Token::DO
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::TRY
                | Token::WHILE
                | Token::WITH
                | Token::SWITCH_BODY => {
                    // NOTE: TRY has up to 3 child blocks:
                    // TRY
                    //   BLOCK
                    //   BLOCK
                    //     CATCH
                    //   BLOCK
                    // Note that there is an explicit CATCH token but no explicit
                    // FINALLY token. For simplicity, we consider each BLOCK
                    // a separate basic BLOCK.
                    return true;
                }
                Token::CLASS => {
                    // The name and `extends` clause are evaluated unconditionally, but every
                    // child of a class is still treated as a separate block. Passes like
                    // InlineVariables only inline within a single basic block, and rely on this
                    // to avoid inlining declarations into an `extends` clause (e.g. undoing
                    // Es6RewriteClassExtendsExpressions).
                    return true;
                }
                Token::IF | Token::LABEL => {
                    // The if condition or label name is not a boundary, but the corresponding
                    // block is.
                    return Some(n) != parent.get_first_child(ast);
                }
                Token::CASE => {
                    // The case body is a boundary: it can be entered by fallthrough from an earlier
                    // case without evaluating this case's test expression. See
                    // provablyExecutesBefore.
                    return Some(n) != parent.get_first_child(ast);
                }
                _ => {}
            }
            if EvaluationOrder::is_conditional_child(ast, n) {
                // e.g. the right-hand side of `&&`, either arm of `?:`, or a destructuring
                // default value.
                return true;
            }
        }

        n.is_case(ast)
    }

    /// Rust-only (performance divergence): whether `root` begins a loop basic block, shared by
    /// `BasicBlock::new` and `ReferenceCollector`'s `InferConsts` leaf fast path.
    pub(crate) fn is_loop_root(ast: &Ast, root: NodeId) -> bool {
        root.get_parent(ast).is_some_and(|parent| {
            matches!(
                parent.get_token(ast),
                Token::DO
                    | Token::WHILE
                    | Token::FOR
                    | Token::FOR_OF
                    | Token::FOR_AWAIT_OF
                    | Token::FOR_IN
            )
        })
    }

    /// Creates a new block.
    ///
    /// `parent`: The containing block. `root`: The root node of the block.
    // port: BasicBlock#BasicBlock
    pub fn new(ast: &Ast, parent: Option<Rc<BasicBlock>>, root: NodeId) -> Rc<BasicBlock> {
        let is_function = root.is_function(ast);
        let is_loop = Self::is_loop_root(ast, root);
        let is_case_body = root
            .get_parent(ast)
            .is_some_and(|p| p.is_case(ast) && root.is_block(ast));
        Rc::new(BasicBlock {
            parent,
            root,
            is_function,
            is_loop,
            is_case_body,
        })
    }

    // port: BasicBlock#getParent
    pub fn get_parent(&self) -> Option<&Rc<BasicBlock>> {
        self.parent.as_ref()
    }

    /// Determines whether this block is equivalent to the very first block that is created when
    /// reference collection traversal enters global scope. Note that when traversing a single
    /// script in a hot-swap fashion a new instance of `BasicBlock` is created.
    // port: BasicBlock#isGlobalScopeBlock
    pub fn is_global_scope_block(&self) -> bool {
        self.get_parent().is_none()
    }

    /// Determines whether this block is guaranteed to begin executing before the given block
    /// does.
    // port: BasicBlock#provablyExecutesBefore
    pub fn provably_executes_before(&self, that_block: &BasicBlock) -> bool {
        // If thatBlock is a descendant of this block, and there are no hoisted
        // blocks between them, then this block must start before thatBlock.
        let mut current_block: Option<&BasicBlock> = Some(that_block);
        while let Some(block) = current_block {
            if std::ptr::eq(block, self) {
                break;
            }
            let parent_block = block.get_parent().map(|p| &**p);
            if block.is_case_body && parent_block.is_some_and(|p| std::ptr::eq(p, self)) {
                // In `case init: body`, the body can be reached by fallthrough from an earlier
                // case without evaluating the `init` test expression.
                return false;
            }
            current_block = parent_block;
        }

        if current_block.is_some_and(|block| std::ptr::eq(block, self)) {
            return true;
        }
        self.is_global_scope_block() && that_block.is_global_scope_block()
    }

    // port: BasicBlock#isFunction
    pub fn is_function(&self) -> bool {
        self.is_function
    }

    // port: BasicBlock#isLoop
    pub fn is_loop(&self) -> bool {
        self.is_loop
    }

    // port: BasicBlock#getRoot
    pub fn get_root(&self) -> NodeId {
        self.root
    }

    // port: BasicBlock#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        format!("BasicBlock @ {}", self.root.to_string(ast))
    }
}
