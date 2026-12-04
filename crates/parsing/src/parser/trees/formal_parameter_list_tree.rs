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
//   src/com/google/javascript/jscomp/parsing/parser/trees/FormalParameterListTree.java.

//! Port of FormalParameterListTree.java.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct FormalParameterListTree {
    pub parameters: TreeList,
    pub comma_positions: PosList,
    pub has_trailing_comma: bool,
}

impl FormalParameterListTree {
    // port: FormalParameterListTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        parameters: TreeList,
        has_trailing_comma: bool,
        comma_positions: PosList,
    ) -> Tree {
        let num_params = parameters.len() as i32;
        let num_commas = comma_positions.len() as i32;
        assert!(
            num_commas <= num_params && num_commas >= num_params - 1,
            "Unexpected # of comma and formal params.\nparams: {:?}\ncomma positions: {:?}",
            arena.tree_list(parameters),
            arena.pos_list(comma_positions)
        );
        arena.alloc(
            location,
            ParseTreeData::FormalParameterListTree(Self {
                parameters,
                comma_positions,
                has_trailing_comma,
            }),
        )
    }
}
