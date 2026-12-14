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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/BasicBlock.java.

//! Port of `BasicBlock.java`.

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
    /// Rust-only (performance divergence): boundary classification of a parent token's children,
    /// mirroring `BasicBlock::is_block_boundary` and `EvaluationOrder::is_conditional_child`:
    /// `0` = no child is a boundary (other than `Token::CASE`), `1` = every child is a boundary,
    /// `2` = every child except the first is a boundary.
    pub(crate) const PARENT_BOUNDARY_NONE: u8 = 0;
    pub(crate) const PARENT_BOUNDARY_ALL: u8 = 1;
    pub(crate) const PARENT_BOUNDARY_NON_FIRST: u8 = 2;

    #[inline(always)]
    pub(crate) const fn parent_boundary_mode(parent_token: Token) -> u8 {
        match parent_token {
            Token::DO
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::TRY
            | Token::WHILE
            | Token::WITH
            | Token::SWITCH_BODY
            | Token::CLASS => Self::PARENT_BOUNDARY_ALL,
            Token::IF
            | Token::LABEL
            | Token::CASE
            | Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::ASSIGN_AND
            | Token::ASSIGN_OR
            | Token::ASSIGN_COALESCE
            | Token::HOOK
            | Token::OPTCHAIN_GETPROP
            | Token::OPTCHAIN_GETELEM
            | Token::OPTCHAIN_CALL
            | Token::DEFAULT_VALUE => Self::PARENT_BOUNDARY_NON_FIRST,
            _ => Self::PARENT_BOUNDARY_NONE,
        }
    }

    /// Returns true if `n` marks the start of a new basic block under `parent`.
    // port: BasicBlock#isBlockBoundary
    #[inline]
    pub fn is_block_boundary(ast: &Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        // Rust-only (performance divergence): fold `EvaluationOrder::is_conditional_child` into a
        // single match on `parent`'s token so `parent` and its token are read once instead of twice.
        if let Some(parent) = parent {
            match Self::parent_boundary_mode(parent.get_token(ast)) {
                Self::PARENT_BOUNDARY_ALL => return true,
                Self::PARENT_BOUNDARY_NON_FIRST => {
                    // The if condition, label name, case test, LHS of short-circuit/nullish ops,
                    // hook condition, optchain receiver, or default-value target is not a boundary;
                    // subsequent children are.
                    return Some(n) != parent.get_first_child(ast);
                }
                _ => {}
            }
        }

        n.is_case(ast)
    }

    /// Rust-only (performance divergence): whether `root` begins a loop basic block, shared by
    /// `BasicBlock::new` and `ReferenceCollector`'s `InferConsts` leaf fast path.
    #[inline]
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
        let root_token = root.get_token(ast);
        let is_function = root_token == Token::FUNCTION;
        let (is_loop, is_case_body) = match root.get_parent(ast) {
            Some(p) => match p.get_token(ast) {
                Token::DO
                | Token::WHILE
                | Token::FOR
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::FOR_IN => (true, false),
                Token::CASE => (false, root_token == Token::BLOCK),
                _ => (false, false),
            },
            None => (false, false),
        };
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
