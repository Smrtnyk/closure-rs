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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/jscomp/parsing/parser/trees/TemplateLiteralPortionTree.java.

//! Port of TemplateLiteralPortionTree.java.
use super::*;

// A production representing a literal portion of a template literal.
// Eg: `hello`.
#[derive(Clone, Copy, Debug)]
pub struct TemplateLiteralPortionTree {
    pub value: TokenId,
}

impl TemplateLiteralPortionTree {
    // port: TemplateLiteralPortionTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(arena: &mut ParseTreeArena, location: SourceRange, value: Token) -> Tree {
        let value = arena.alloc_token(value);
        arena.alloc(
            location,
            ParseTreeData::TemplateLiteralPortionTree(Self { value }),
        )
    }
}
