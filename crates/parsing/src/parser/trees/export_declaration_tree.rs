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
//   src/com/google/javascript/jscomp/parsing/parser/trees/ExportDeclarationTree.java.

//! Port of ExportDeclarationTree.java.
use super::*;

#[derive(Clone, Copy, Debug)]
pub struct ExportDeclarationTree {
    // VariableStatement, Declaration (let, const, function or class),
    // or default with assignmentExpression
    pub declaration: Option<Tree>,
    pub export_specifier_list: OptTreeList,
    pub from: Option<TokenId>,
    pub is_default: bool,
    pub is_export_all: bool,
}

impl ExportDeclarationTree {
    // port: ExportDeclarationTree#<init>
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        arena: &mut ParseTreeArena,
        location: SourceRange,
        is_default: bool,
        is_export_all: bool,
        declaration: impl Into<Option<Tree>>,
        export_specifier_list: impl Into<Option<TreeList>>,
        from: impl Into<Option<Token>>,
    ) -> Tree {
        let from = arena.alloc_opt_token(from.into());
        arena.alloc(
            location,
            ParseTreeData::ExportDeclarationTree(Self {
                declaration: declaration.into(),
                export_specifier_list: OptTreeList::from_option(export_specifier_list.into()),
                from,
                is_default,
                is_export_all,
            }),
        )
    }
}
