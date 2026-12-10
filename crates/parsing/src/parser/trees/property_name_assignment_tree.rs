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
//   src/com/google/javascript/jscomp/parsing/parser/trees/PropertyNameAssignmentTree.java.

//! Port of PropertyNameAssignmentTree.java.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct PropertyNameAssignmentTree {
    pub name: TokenId,

    // May be null in ES6 and above.
    pub value: Option<Tree>,
}

impl PropertyNameAssignmentTree {
    // port: PropertyNameAssignmentTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        name: Token,
        value: impl Into<Option<Tree>>,
    ) -> Tree {
        let name = arena.alloc_token(name);
        arena.alloc(
            location,
            ParseTreeData::PropertyNameAssignmentTree(Self {
                name,
                value: value.into(),
            }),
        )
    }
}
