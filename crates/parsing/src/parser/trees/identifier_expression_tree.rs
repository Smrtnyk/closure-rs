/*
 * Copyright 2011 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/parsing/parser/trees/IdentifierExpressionTree.java.

//! Port of IdentifierExpressionTree.java.
use super::*;

// Rust-only (performance divergence): identifier expressions always share `ParseTree::location`,
// so store only a 4B `IdentId` indexing compact `IdentifierToken` storage (no duplicate range).
#[derive(Clone, Copy, Debug)]
pub struct IdentifierExpressionTree {
    pub ident: Option<IdentId>,
}

impl IdentifierExpressionTree {
    // port: IdentifierExpressionTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        identifier_token: impl Into<Option<Token>>,
    ) -> Tree {
        let ident = arena.alloc_opt_ident(identifier_token.into());
        arena.alloc(
            location,
            ParseTreeData::IdentifierExpressionTree(Self { ident }),
        )
    }
}
