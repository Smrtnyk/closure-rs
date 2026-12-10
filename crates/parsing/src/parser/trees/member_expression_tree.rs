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
//   src/com/google/javascript/jscomp/parsing/parser/trees/MemberExpressionTree.java.

//! Port of MemberExpressionTree.java.
use super::*;

// Rust-only (performance divergence): store `member_name` in compact 32B `arena.identifiers`
// plus its start position inline (end matches the tree's end), avoiding 64B `Token` entries for
// the hottest member-access expression node.
#[derive(Clone, Copy, Debug)]
pub struct MemberExpressionTree {
    pub operand: Tree,
    pub member_name: Option<IdentId>,
    pub name_start_offset: i32,
    pub name_start_line: i32,
    pub name_start_column: i32,
}

impl MemberExpressionTree {
    // port: MemberExpressionTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        operand: Tree,
        member_name: impl Into<Option<Token>>,
    ) -> Tree {
        let (member_name, name_start_offset, name_start_line, name_start_column) =
            match member_name.into() {
                Some(tok) => {
                    let start = tok.location.start;
                    (
                        Some(arena.alloc_ident(tok)),
                        start.offset,
                        start.line,
                        start.column,
                    )
                }
                None => (None, 0, 0, 0),
            };
        arena.alloc(
            location,
            ParseTreeData::MemberExpressionTree(Self {
                operand,
                member_name,
                name_start_offset,
                name_start_line,
                name_start_column,
            }),
        )
    }
}
