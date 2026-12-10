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
//   src/com/google/javascript/jscomp/parsing/parser/trees/LiteralExpressionTree.java.

//! Port of LiteralExpressionTree.java.
use super::*;

// Rust-only (performance divergence): literals share `ParseTree::location` and slice raw text
// from `SourceFile`, so no `Token` entry or `JsString` is stored in the arena.
#[derive(Clone, Copy, Debug)]
pub struct LiteralExpressionTree {
    pub literal_type: TokenType,
    pub has_unescaped_unicode_sep: bool,
    pub has_numeric_separator: bool,
}

impl LiteralExpressionTree {
    // port: LiteralExpressionTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(arena: &mut ParseTreeArena, location: SourceRange, literal_token: Token) -> Tree {
        arena.alloc(
            location,
            ParseTreeData::LiteralExpressionTree(Self {
                literal_type: literal_token.type_,
                has_unescaped_unicode_sep: literal_token
                    .has_unescaped_unicode_line_or_paragraph_separator(),
                has_numeric_separator: literal_token.has_numeric_separator(),
            }),
        )
    }
}
