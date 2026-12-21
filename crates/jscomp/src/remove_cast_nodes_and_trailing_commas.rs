/*
 * Copyright 2021 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/RemoveCastNodesAndTrailingCommas.java.

//! Port of RemoveCastNodesAndTrailingCommas.java: normalizes CAST nodes and TRAILING_COMMA
//! properties out of the AST.
use crate::abstract_compiler::AbstractCompiler;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::{
    AbstractPostOrderCallback, AbstractPostOrderCallbackInterface, NodeTraversal,
};
use closure_rhino::{check_argument, node::NodeId, token::Token};

/// The nodes that can have a trailing comma.
const TRAILING_COMMA_TOKENS: &[Token] = &[
    Token::ARRAYLIT,
    Token::CALL,
    Token::PARAM_LIST,
    Token::NEW,
    Token::OBJECTLIT,
    Token::OPTCHAIN_CALL,
];

/// port: RemoveCastNodesAndTrailingCommas
pub struct RemoveCastNodesAndTrailingCommas {
    remove_casts: bool,
    remove_trailing_commas: bool,
}

impl Default for RemoveCastNodesAndTrailingCommas {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoveCastNodesAndTrailingCommas {
    // port: RemoveCastNodesAndTrailingCommas#RemoveCastNodesAndTrailingCommas(AbstractCompiler)
    pub fn new() -> Self {
        Self::with_options(
            /* removeCasts= */ true, /* removeTrailingCommas= */ true,
        )
    }

    // port: RemoveCastNodesAndTrailingCommas#RemoveCastNodesAndTrailingCommas(AbstractCompiler,boolean,boolean)
    pub fn with_options(remove_casts: bool, remove_trailing_commas: bool) -> Self {
        check_argument!(
            remove_casts || remove_trailing_commas,
            "At least one of removeCasts or removeTrailingCommas must be true"
        );
        Self {
            remove_casts,
            remove_trailing_commas,
        }
    }
}

impl CompilerPass for RemoveCastNodesAndTrailingCommas {
    // port: RemoveCastNodesAndTrailingCommas#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Rust-only (performance divergence): without a CAST in the arena the traversal could only
        // clear trailing commas, which one scan of the property masks finds.
        if !(self.remove_casts && compiler.has_seen_token(Token::CAST)) {
            if self.remove_trailing_commas {
                compiler
                    .ast
                    .clear_trailing_commas_below([externs, root], TRAILING_COMMA_TOKENS);
            }
            return;
        }
        NodeTraversal::traverse_roots(
            compiler,
            &mut AbstractPostOrderCallback::new(RemoveCastsAndTrailingCommasCallback {
                remove_casts: self.remove_casts,
                remove_trailing_commas: self.remove_trailing_commas,
            }),
            externs,
            root,
        );
    }
}

/// port: RemoveCastNodesAndTrailingCommas.RemoveCastsAndTrailingCommasCallback
struct RemoveCastsAndTrailingCommasCallback {
    remove_casts: bool,
    remove_trailing_commas: bool,
}

impl AbstractPostOrderCallbackInterface for RemoveCastsAndTrailingCommasCallback {
    // port: RemoveCastNodesAndTrailingCommas.RemoveCastsAndTrailingCommasCallback#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        let token = n.get_token(t);
        if token == Token::CAST {
            if self.remove_casts {
                t.get_compiler().report_change_to_enclosing_scope(n);
                let first_child = n.remove_first_child(t).unwrap();
                n.replace_with(t, first_child);
            }
        } else if self.remove_trailing_commas && TRAILING_COMMA_TOKENS.contains(&token) {
            n.set_trailing_comma(t, false);
        }
    }
}
