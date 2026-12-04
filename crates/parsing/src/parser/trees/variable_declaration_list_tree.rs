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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/jscomp/parsing/parser/trees/VariableDeclarationListTree.java.

//! Port of VariableDeclarationListTree.java.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct VariableDeclarationListTree {
    pub declaration_type: TokenType, // const, var, let
    pub declarations: TreeList,
}

impl VariableDeclarationListTree {
    // port: VariableDeclarationListTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        declaration_type: TokenType,
        declarations: TreeList,
    ) -> Tree {
        arena.alloc(
            location,
            ParseTreeData::VariableDeclarationListTree(Self {
                declaration_type,
                declarations,
            }),
        )
    }
}
